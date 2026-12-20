//! Treemaps (`treemap-beta` / `treemap`): AST, parser, and a squarified layout.
//!
//! The hierarchy comes from indentation: `"Section"` lines group the more-indented lines
//! beneath them, and `"Leaf": value` lines are leaves. Rectangles are sized by value with the
//! squarified algorithm of Bruls, Huizing and van Wijk; leaves take the palette colour of
//! their top-level section.

use std::collections::BTreeMap;

use super::common::parse_class_def;
#[cfg(feature = "layout")]
use super::common::resolve_style;
#[cfg(feature = "layout")]
use crate::config::Config;
use crate::config::ConfigValue;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::model::Role;
#[cfg(feature = "layout")]
use crate::scene::{Anchor, Item, Point, Rect, RectItem, Scene, TextItem};
use crate::source::Preprocessed;
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::{Label, str_cells};
use crate::text::{decode_entities, sanitize};

/// A node: a section (with children) or a leaf (with a value).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TreemapNode {
    /// Name.
    pub name: String,
    /// Own value: leaves always have one; sections normally do not.
    pub value: Option<f64>,
    /// Children (empty for leaves).
    pub children: Vec<Self>,
    /// `:::class` names.
    pub classes: Vec<String>,
    /// Source span.
    pub span: Span,
}

impl TreemapNode {
    /// Whether the node is a section (has children or no value).
    #[must_use]
    pub const fn is_section(&self) -> bool {
        !self.children.is_empty() || self.value.is_none()
    }

    /// The node's total: its value for a leaf, the sum of its children for a section.
    #[must_use]
    pub fn total(&self) -> f64 {
        if self.children.is_empty() {
            self.value.unwrap_or(0.0).max(0.0)
        } else {
            self.children.iter().map(Self::total).sum()
        }
    }

    fn count(&self) -> usize {
        1 + self.children.iter().map(Self::count).sum::<usize>()
    }
}

/// How values are written (the `treemap.valueFormat` d3-format subset).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ValueFormat {
    /// Currency prefix (`$`).
    pub currency: bool,
    /// Thousands separators (`,`).
    pub grouping: bool,
    /// Fixed decimals (`.2`).
    pub precision: Option<usize>,
    /// Type: `f` fixed, `%` percent, `d` integer, `s` SI prefix, or none (shortest).
    pub kind: Option<char>,
}

impl ValueFormat {
    /// Parse a d3-format specifier such as `,`, `$,.2f`, `.1%`, `d` or `.3s`. Numeral.js
    /// style `$0,0` / `0,0.00` is accepted too.
    #[must_use]
    pub fn parse(spec: &str) -> Self {
        let mut format = Self::default();
        let spec = spec.trim();
        // Numeral.js style: `$0,0.00`.
        if spec.contains('0') && !spec.contains('f') && !spec.contains('%') {
            format.currency = spec.starts_with('$');
            format.grouping = spec.contains(',');
            if let Some((_, decimals)) = spec.split_once('.') {
                format.precision = Some(decimals.chars().filter(|c| *c == '0').count());
                format.kind = Some('f');
            }
            return format;
        }
        let mut rest = spec;
        if let Some(after) = rest.strip_prefix('$') {
            format.currency = true;
            rest = after;
        }
        if let Some(after) = rest.strip_prefix(',') {
            format.grouping = true;
            rest = after;
        }
        if let Some(after) = rest.strip_prefix('.') {
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            format.precision = digits.parse().ok();
            rest = &after[digits.len()..];
        }
        format.kind = rest
            .chars()
            .next()
            .filter(|c| matches!(c, 'f' | '%' | 'd' | 's'));
        format
    }

    /// Format a value.
    #[must_use]
    pub fn format(&self, value: f64) -> String {
        let (number, suffix) = match self.kind {
            Some('%') => (value * 100.0, "%"),
            Some('s') => si(value),
            _ => (value, ""),
        };
        let precision = match self.kind {
            Some('d') => Some(0),
            Some('f' | '%') => Some(
                self.precision
                    .unwrap_or_else(|| if self.kind == Some('f') { 6 } else { 0 }),
            ),
            _ => self.precision,
        };
        let mut text = precision.map_or_else(
            || super::pie::format_number(number),
            |p| format!("{number:.p$}"),
        );
        if self.grouping {
            text = group(&text);
        }
        let sign = if text.starts_with('-') {
            text.remove(0);
            "-"
        } else {
            ""
        };
        format!(
            "{sign}{}{text}{suffix}",
            if self.currency { "$" } else { "" }
        )
    }
}

/// Scale to an SI prefix: (scaled value, prefix).
fn si(value: f64) -> (f64, &'static str) {
    let magnitude = value.abs();
    for (limit, prefix) in [(1e12, "T"), (1e9, "G"), (1e6, "M"), (1e3, "k")] {
        if magnitude >= limit {
            return (value / limit, prefix);
        }
    }
    (value, "")
}

/// Insert thousands separators into the integer part of a decimal string.
fn group(text: &str) -> String {
    let (sign, body) = text
        .strip_prefix('-')
        .map_or(("", text), |rest| ("-", rest));
    let (int, frac) = body
        .split_once('.')
        .map_or((body, None), |(i, f)| (i, Some(f)));
    let mut out = String::new();
    for (index, ch) in int.chars().enumerate() {
        if index > 0 && (int.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    frac.map_or_else(|| format!("{sign}{out}"), |f| format!("{sign}{out}.{f}"))
}

/// A parsed treemap.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Treemap {
    /// `title`.
    pub title: Option<String>,
    /// Top-level nodes.
    pub roots: Vec<TreemapNode>,
    /// `classDef` styles.
    pub class_defs: BTreeMap<String, Style>,
    /// `treemap.valueFormat`.
    pub value_format: ValueFormat,
    /// `treemap.showValues` (default true).
    pub show_values: bool,
}

/// Split `"Name": 12:::class` (or `Name`) into name, value and classes.
fn parse_item(text: &str, span: Span) -> ParseResult<(String, Option<f64>, Vec<String>)> {
    let (body, classes) = text.find(":::").map_or_else(
        || (text.trim(), Vec::new()),
        |at| {
            (
                text[..at].trim(),
                text[at + 3..]
                    .split(',')
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
                    .collect(),
            )
        },
    );
    let (name, rest) =
        if let Some(quoted) = body.strip_prefix('"') {
            let Some(end) = quoted.find('"') else {
                return Err(ParseError::new(span, "unterminated string")
                    .with_help("close the name with `\"`"));
            };
            (quoted[..end].to_string(), quoted[end + 1..].trim())
        } else if let Some(quoted) = body.strip_prefix('\'') {
            let Some(end) = quoted.find('\'') else {
                return Err(ParseError::new(span, "unterminated string")
                    .with_help("close the name with `'`"));
            };
            (quoted[..end].to_string(), quoted[end + 1..].trim())
        } else {
            match body.rsplit_once(':') {
                Some((name, value)) => (name.trim().to_string(), value.trim()),
                None => (body.to_string(), ""),
            }
        };
    let rest = rest.strip_prefix(':').map_or(rest, str::trim);
    let value = if rest.is_empty() {
        None
    } else {
        let number = rest.replace('_', "");
        let value: f64 = number.parse().map_err(|_| {
            ParseError::new(span, format!("`{rest}` is not a number"))
                .with_help("leaves look like `\"Leaf\": 12`")
        })?;
        if !value.is_finite() || value < 0.0 {
            return Err(ParseError::new(span, "values must be non-negative numbers"));
        }
        Some(value)
    };
    let name = sanitize(&decode_entities(&name));
    if name.is_empty() {
        return Err(ParseError::new(span, "a node needs a name")
            .with_help("write `\"Name\"` or `\"Name\": 12`"));
    }
    Ok((name, value, classes))
}

/// Parse a treemap.
///
/// # Errors
/// Returns an error for malformed names or values, a leaf with children, and an empty
/// diagram.
pub fn parse(pre: &Preprocessed) -> ParseResult<Treemap> {
    let src = pre.body.as_str();
    let start = pre.keyword_span.end;
    let header_end = src[start..].find('\n').map_or(src.len(), |i| start + i);
    let header = src[start..header_end].trim();
    if !header.is_empty() {
        return Err(ParseError::new(
            Span::new(start, header_end),
            format!("unexpected `{header}` after treemap"),
        ));
    }
    let treemap_config = pre.config.raw.get("treemap");
    let mut treemap = Treemap {
        value_format: treemap_config
            .and_then(|t| t.get("valueFormat"))
            .and_then(ConfigValue::as_string)
            .map(|f| ValueFormat::parse(&f))
            .unwrap_or_default(),
        show_values: treemap_config
            .and_then(|t| t.get("showValues"))
            .and_then(ConfigValue::as_bool)
            .unwrap_or(true),
        ..Treemap::default()
    };
    // Stack of (indent, path into the tree).
    let mut stack: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut offset = header_end;
    for raw in src.get(header_end..).unwrap_or("").split_inclusive('\n') {
        let line_start = offset;
        offset += raw.len();
        let text = raw.trim();
        if text.is_empty() {
            continue;
        }
        let lead = raw.len() - raw.trim_start().len();
        let span = Span::new(line_start + lead, line_start + lead + text.len());
        let indent: usize = raw[..lead]
            .chars()
            .map(|c| if c == '\t' { 4 } else { 1 })
            .sum();
        if let Some(rest) = text.strip_prefix("classDef ") {
            let (names, style) = parse_class_def(rest).ok_or_else(|| {
                ParseError::new(span, "malformed classDef")
                    .with_help("write `classDef name fill:#f96,stroke:#333`")
            })?;
            for name in names {
                treemap.class_defs.insert(name, style.clone());
            }
            continue;
        }
        if let Some(rest) = text.strip_prefix("title ") {
            treemap.title = Some(sanitize(&decode_entities(rest.trim())));
            continue;
        }
        let (name, value, classes) = parse_item(text.trim_end_matches(';'), span)?;
        let node = TreemapNode {
            name,
            value,
            children: Vec::new(),
            classes,
            span,
        };
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        let path = if let Some((_, parent)) = stack.last() {
            let parent_node = node_at(&mut treemap.roots, parent);
            if parent_node.value.is_some() && parent_node.children.is_empty() {
                return Err(ParseError::new(
                    span,
                    format!(
                        "`{}` has a value, so it cannot have children",
                        parent_node.name
                    ),
                )
                .with_help("remove the parent's value to make it a section"));
            }
            parent_node.children.push(node);
            let mut path = parent.clone();
            path.push(parent_node.children.len() - 1);
            path
        } else {
            treemap.roots.push(node);
            vec![treemap.roots.len() - 1]
        };
        stack.push((indent, path));
    }
    if treemap.roots.is_empty() {
        return Err(ParseError::new(pre.keyword_span, "treemap has no nodes")
            .with_help("add sections such as `\"Section\"` and leaves such as `\"Leaf\": 10`"));
    }
    Ok(treemap)
}

fn node_at<'a>(roots: &'a mut [TreemapNode], path: &[usize]) -> &'a mut TreemapNode {
    let mut node = &mut roots[path[0]];
    for &index in &path[1..] {
        node = &mut node.children[index];
    }
    node
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub fn element_count(treemap: &Treemap) -> usize {
    treemap.roots.iter().map(TreemapNode::count).sum()
}

#[cfg(feature = "layout")]
/// Squarify `values` (all positive, any order) into `rect`; returns one rect per value, in the
/// order given.
#[must_use]
pub fn squarify(values: &[f64], rect: Rect) -> Vec<Rect> {
    let mut out = vec![Rect::default(); values.len()];
    let total: f64 = values.iter().copied().filter(|v| *v > 0.0).sum();
    if total <= 0.0 || rect.width <= 0.0 || rect.height <= 0.0 {
        return out;
    }
    let mut order: Vec<usize> = (0..values.len()).filter(|&i| values[i] > 0.0).collect();
    order.sort_by(|&a, &b| values[b].total_cmp(&values[a]).then(a.cmp(&b)));
    let scale = rect.width * rect.height / total;
    let areas: Vec<f64> = order.iter().map(|&i| values[i] * scale).collect();
    let mut free = rect;
    let mut start = 0;
    while start < areas.len() {
        let side = free.width.min(free.height);
        // Grow the row while the worst aspect ratio improves.
        let mut end = start + 1;
        let worst = |row: &[f64]| -> f64 {
            let sum: f64 = row.iter().sum();
            let (lo, hi) = row.iter().fold((f64::INFINITY, 0.0_f64), |(lo, hi), a| {
                (lo.min(*a), hi.max(*a))
            });
            let s2 = side * side;
            let sum2 = sum * sum;
            (s2 * hi / sum2).max(sum2 / (s2 * lo))
        };
        while end < areas.len() && worst(&areas[start..=end]) <= worst(&areas[start..end]) {
            end += 1;
        }
        let row = &areas[start..end];
        let sum: f64 = row.iter().sum();
        let last = end == areas.len();
        if free.width >= free.height {
            // A column on the left.
            let w = if last { free.width } else { sum / free.height };
            let mut y = free.y;
            for (k, area) in row.iter().enumerate() {
                let h = if k + 1 == row.len() {
                    free.bottom() - y
                } else {
                    area / w
                };
                out[order[start + k]] = Rect::new(free.x, y, w, h);
                y += h;
            }
            free = Rect::new(free.x + w, free.y, free.width - w, free.height);
        } else {
            // A row on top.
            let h = if last { free.height } else { sum / free.width };
            let mut x = free.x;
            for (k, area) in row.iter().enumerate() {
                let w = if k + 1 == row.len() {
                    free.right() - x
                } else {
                    area / h
                };
                out[order[start + k]] = Rect::new(x, free.y, w, h);
                x += w;
            }
            free = Rect::new(free.x, free.y + h, free.width, free.height - h);
        }
        start = end;
    }
    out
}

#[cfg(feature = "layout")]
struct Ctx<'a> {
    treemap: &'a Treemap,
    metrics: &'a Metrics<'a>,
    padding: f64,
    header: f64,
    items: Vec<Item>,
    texts: Vec<Item>,
    current_color: u8,
    /// A sole top-level section: its children take the palette colours instead.
    recolor: Option<Span>,
}

#[cfg(feature = "layout")]
impl Ctx<'_> {
    fn style(&self, node: &TreemapNode) -> Style {
        resolve_style(&self.treemap.class_defs, &node.classes, &Style::default())
    }

    fn label_text(&self, node: &TreemapNode) -> Vec<String> {
        let mut lines = vec![node.name.clone()];
        if self.treemap.show_values && node.value.is_some() {
            lines.push(self.treemap.value_format.format(node.total()));
        }
        lines
    }

    /// Lay out `node` in `rect` (pixels).
    fn pixels(&mut self, node: &TreemapNode, rect: Rect, color: u8) {
        let style = self.style(node);
        let fits = |lines: &[String], rect: Rect, m: &Metrics<'_>| {
            #[allow(clippy::cast_precision_loss)] // Line counts are small.
            let h = lines.len() as f64 * m.line_height() * 0.85;
            lines
                .iter()
                .all(|l| m.text_width(l).mul_add(0.85, 8.0) <= rect.width)
                && h + 4.0 <= rect.height
        };
        if node.is_section() {
            self.items.push(Item::Rect(RectItem {
                rect,
                role: Role::SeriesBackground(color),
                style: style.clone(),
                ..RectItem::default()
            }));
            let mut header = node.name.clone();
            if self.treemap.show_values {
                header = format!(
                    "{header}  {}",
                    self.treemap.value_format.format(node.total())
                );
            }
            if fits(std::slice::from_ref(&header), rect, self.metrics) {
                self.texts.push(Item::Text(TextItem {
                    pos: Point::new(rect.x + 6.0, rect.y + self.header / 2.0),
                    anchor: Anchor::Start,
                    label: Label::plain(&header),
                    role: Role::Text,
                    style: style.color().map_or_else(Style::default, |c| {
                        Style::parse(&format!("color:{}", c.hex()))
                    }),
                    scale: 0.85,
                    bold: true,
                    ..TextItem::default()
                }));
            }
            let inner = Rect::new(
                rect.x + self.padding,
                rect.y + self.header,
                2.0f64.mul_add(-self.padding, rect.width),
                rect.height - self.header - self.padding,
            );
            let color = (self.recolor != Some(node.span)).then_some(color);
            self.children_pixels(node, inner, color);
        } else {
            self.items.push(Item::Rect(RectItem {
                rect,
                role: Role::Series(color),
                style: style.clone(),
                ..RectItem::default()
            }));
            let lines = self.label_text(node);
            if fits(&lines, rect, self.metrics) {
                let mut label = Label::default();
                for line in &lines {
                    label.lines.extend(Label::plain(line).lines);
                }
                self.texts.push(Item::Text(TextItem {
                    pos: rect.center(),
                    anchor: Anchor::Middle,
                    label,
                    role: Role::Series(color),
                    style: style.color().map_or_else(Style::default, |c| {
                        Style::parse(&format!("color:{}", c.hex()))
                    }),
                    scale: 0.85,
                    ..TextItem::default()
                }));
            }
        }
    }

    fn children_pixels(&mut self, node: &TreemapNode, inner: Rect, color: Option<u8>) {
        if inner.width <= 1.0 || inner.height <= 1.0 {
            return;
        }
        let values: Vec<f64> = node.children.iter().map(TreemapNode::total).collect();
        let gap = self.padding / 2.0;
        let rects = squarify(&values, inner);
        for (index, (child, r)) in node.children.iter().zip(rects).enumerate() {
            if r.width <= 0.0 || r.height <= 0.0 {
                continue;
            }
            let shrunk = Rect::new(
                r.x + gap / 2.0,
                r.y + gap / 2.0,
                (r.width - gap).max(0.5),
                (r.height - gap).max(0.5),
            );
            let color = color.unwrap_or_else(|| u8::try_from(index % 12).unwrap_or(0));
            self.pixels(child, shrunk, color);
        }
    }

    /// Lay out `node` on the cell grid. `(x0, y0)`–`(x1, y1)` are the inclusive border
    /// coordinates; neighbours share border lines.
    #[allow(clippy::many_single_char_names)] // Grid corners.
    fn cells(&mut self, node: &TreemapNode, (x0, y0, x1, y1): (i64, i64, i64, i64), color: u8) {
        let style = self.style(node);
        #[allow(clippy::cast_precision_loss)] // Grid coordinates are small.
        let rect = Rect::new(
            x0 as f64,
            y0 as f64,
            (x1 - x0 + 1) as f64,
            (y1 - y0 + 1) as f64,
        );
        let inner_w = usize::try_from(x1 - x0 - 1).unwrap_or(0);
        let inner_h = usize::try_from(y1 - y0 - 1).unwrap_or(0);
        self.items.push(Item::Rect(RectItem {
            rect,
            role: if node.is_section() {
                Role::Cluster
            } else {
                Role::Series(color)
            },
            style: style.clone(),
            outline_only: true,
            ..RectItem::default()
        }));
        let text_style = style.color().map_or_else(Style::default, |c| {
            Style::parse(&format!("color:{}", c.hex()))
        });
        if node.is_section() {
            let mut header = node.name.clone();
            if self.treemap.show_values {
                header = format!(
                    "{header} ({})",
                    self.treemap.value_format.format(node.total())
                );
            }
            if inner_h >= 1 && inner_w >= 3 {
                #[allow(clippy::cast_precision_loss)] // Grid coordinates are small.
                self.texts.push(Item::Text(TextItem {
                    pos: Point::new(x0 as f64 + 2.0, y0 as f64 + 1.5),
                    anchor: Anchor::Start,
                    label: Label::plain(&super::gantt::truncate(&header, inner_w - 2)),
                    role: Role::Series(color),
                    style: text_style,
                    scale: 1.0,
                    bold: true,
                    ..TextItem::default()
                }));
            }
            if y1 - (y0 + 2) >= 2 && x1 - x0 >= 2 {
                self.children_cells(node, (x0, y0 + 2, x1, y1));
            }
        } else {
            let lines = self.label_text(node);
            let fits = lines.len() <= inner_h && lines.iter().all(|l| str_cells(l) <= inner_w);
            let shown: Vec<String> = if fits {
                lines
            } else if inner_h >= 1 && str_cells(&lines[0]) <= inner_w {
                vec![lines[0].clone()]
            } else if inner_h >= 1 && inner_w >= 3 {
                vec![super::gantt::truncate(&lines[0], inner_w)]
            } else {
                Vec::new()
            };
            if !shown.is_empty() {
                let mut label = Label::default();
                for line in &shown {
                    label.lines.extend(Label::plain(line).lines);
                }
                #[allow(clippy::cast_precision_loss)] // Grid coordinates are small.
                let center_y = (y0 as f64 + 1.0) + inner_h as f64 / 2.0;
                #[allow(clippy::cast_precision_loss)] // Grid coordinates are small.
                let center_x = (x0 as f64 + 1.0 + inner_w as f64 / 2.0).floor();
                self.texts.push(Item::Text(TextItem {
                    pos: Point::new(center_x, center_y),
                    anchor: Anchor::Middle,
                    label,
                    role: Role::Text,
                    style: text_style,
                    scale: 1.0,
                    ..TextItem::default()
                }));
            }
        }
    }

    fn children_cells(&mut self, node: &TreemapNode, area: (i64, i64, i64, i64)) {
        let (x0, y0, x1, y1) = area;
        let values: Vec<f64> = node.children.iter().map(TreemapNode::total).collect();
        #[allow(clippy::cast_precision_loss)] // Grid coordinates are small.
        let rects = squarify(
            &values,
            Rect::new(x0 as f64, y0 as f64, (x1 - x0) as f64, (y1 - y0) as f64),
        );
        let recolor = self.recolor == Some(node.span);
        for (index, (child, r)) in node.children.iter().zip(rects).enumerate() {
            if r.width <= 0.0 || r.height <= 0.0 {
                continue;
            }
            #[allow(clippy::cast_possible_truncation)] // Grid coordinates are small.
            let snap = |v: f64| (v + 1e-6).round() as i64;
            let (cx0, cy0, cx1, cy1) = (snap(r.x), snap(r.y), snap(r.right()), snap(r.bottom()));
            if cx1 <= cx0 || cy1 <= cy0 {
                continue;
            }
            let saved = self.current_color;
            if recolor {
                self.current_color = u8::try_from(index % 12).unwrap_or(0);
            }
            self.cells(child, (cx0, cy0, cx1, cy1), self.current_color);
            self.current_color = saved;
        }
    }
}

#[cfg(feature = "layout")]
/// Lay out a treemap.
#[must_use]
#[allow(clippy::too_many_lines)] // Configuration, then two unit systems.
pub fn layout(treemap: &Treemap, config: &Config, metrics: &Metrics<'_>) -> Scene {
    let cells = metrics.is_cells();
    let section = config.raw.get("treemap");
    let number = |key: &str| {
        section
            .and_then(|t| t.get(key))
            .and_then(ConfigValue::as_f64)
    };
    let padding = if cells {
        0.0
    } else {
        number("padding").unwrap_or(10.0).clamp(0.0, 100.0)
    };
    let diagram_padding = if cells {
        0.0
    } else {
        number("diagramPadding").unwrap_or(8.0).clamp(0.0, 200.0)
    };
    let mut ctx = Ctx {
        treemap,
        metrics,
        padding,
        header: 25.0,
        items: Vec::new(),
        texts: Vec::new(),
        current_color: 0,
        recolor: match treemap.roots.as_slice() {
            [only] if !only.children.is_empty() => Some(only.span),
            _ => None,
        },
    };
    let title_h = treemap
        .title
        .as_ref()
        .map_or(0.0, |_| metrics.pick(40.0, 2.0));
    let root = TreemapNode {
        children: treemap.roots.clone(),
        ..TreemapNode::default()
    };
    let (width, height) = if cells {
        let leaves = count_leaves(&root);
        #[allow(clippy::cast_precision_loss)] // Leaf counts are small.
        let rows = (leaves as f64).mul_add(2.0, 6.0).clamp(10.0, 36.0).round();
        (80.0, rows)
    } else {
        (
            number("width").unwrap_or(800.0).clamp(100.0, 4000.0),
            number("height").unwrap_or(500.0).clamp(100.0, 4000.0),
        )
    };
    if cells {
        #[allow(clippy::cast_possible_truncation)] // Grid sizes are small.
        let (w, h) = (width as i64, height as i64);
        #[allow(clippy::cast_possible_truncation)] // Grid sizes are small.
        let top = title_h as i64;
        // Top-level nodes tile the whole area, coloured by index.
        let values: Vec<f64> = root.children.iter().map(TreemapNode::total).collect();
        #[allow(clippy::cast_precision_loss)] // Grid sizes are small.
        let rects = squarify(
            &values,
            Rect::new(0.0, top as f64, (w - 1) as f64, (h - 1) as f64),
        );
        for (index, (child, r)) in root.children.iter().zip(rects).enumerate() {
            #[allow(clippy::cast_possible_truncation)] // Grid coordinates are small.
            let snap = |v: f64| (v + 1e-6).round() as i64;
            let (x0, y0, x1, y1) = (snap(r.x), snap(r.y), snap(r.right()), snap(r.bottom()));
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let color = u8::try_from(index % 12).unwrap_or(0);
            ctx.current_color = color;
            ctx.cells(child, (x0, y0, x1, y1), color);
        }
    } else {
        let area = Rect::new(
            diagram_padding,
            diagram_padding + title_h,
            2.0f64.mul_add(-diagram_padding, width),
            2.0f64.mul_add(-diagram_padding, height) - title_h,
        );
        ctx.children_pixels(&root, area, None);
    }
    let mut items = std::mem::take(&mut ctx.items);
    items.append(&mut ctx.texts);
    if let Some(title) = &treemap.title {
        items.push(Item::Text(TextItem {
            pos: Point::new(
                if cells {
                    (width / 2.0).floor()
                } else {
                    width / 2.0
                },
                if cells { 0.5 } else { diagram_padding + 16.0 },
            ),
            anchor: Anchor::Middle,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
    }
    Scene {
        width,
        height,
        units: metrics.units,
        items,
        ..Scene::default()
    }
}

#[cfg(feature = "layout")]
fn count_leaves(node: &TreemapNode) -> usize {
    if node.children.is_empty() {
        1
    } else {
        node.children.iter().map(count_leaves).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn treemap(source: &str) -> Treemap {
        parse(&preprocess(source).unwrap()).unwrap()
    }

    #[test]
    fn hierarchy_values_and_classes() {
        let t = treemap(
            "treemap-beta\n\"Section 1\"\n    \"Leaf 1.1\": 12\n    \"Section 1.2\":::important\n      \"Leaf 1.2.1\": 12\n\"Section 2\"\n    \"Leaf 2.1\": 20\n    \"Leaf 2.2\": 25.5:::secondary\nclassDef important fill:#f96;",
        );
        assert_eq!(t.roots.len(), 2);
        assert_eq!(t.roots[0].children.len(), 2);
        assert_eq!(t.roots[0].children[1].classes, ["important"]);
        assert!((t.roots[0].total() - 24.0).abs() < 1e-9);
        assert_eq!(t.roots[1].children[1].value, Some(25.5));
        assert_eq!(t.roots[1].children[1].classes, ["secondary"]);
        assert!(t.class_defs.contains_key("important"));
        assert_eq!(element_count(&t), 7);
    }

    #[test]
    fn errors() {
        let error = |s: &str| parse(&preprocess(s).unwrap()).unwrap_err().message;
        assert!(error("treemap-beta\n\"A\": x").contains("not a number"));
        assert!(error("treemap-beta\n\"A\": 1\n  \"B\": 2").contains("cannot have children"));
        assert!(error("treemap-beta\n").contains("no nodes"));
        assert!(error("treemap-beta\n\"A: 1").contains("unterminated"));
    }

    #[test]
    fn value_formats() {
        assert_eq!(ValueFormat::parse(",").format(1_234_567.0), "1,234,567");
        assert_eq!(ValueFormat::parse("$,.2f").format(1234.5), "$1,234.50");
        assert_eq!(ValueFormat::parse(".1%").format(0.256), "25.6%");
        assert_eq!(ValueFormat::parse("$0,0").format(25000.0), "$25,000");
        assert_eq!(ValueFormat::parse(".2s").format(1500.0), "1.50k");
        assert_eq!(ValueFormat::default().format(12.0), "12");
    }

    #[cfg(feature = "layout")]
    #[test]
    fn squarify_tiles_the_rectangle() {
        let rects = squarify(
            &[6.0, 6.0, 4.0, 3.0, 2.0, 2.0, 1.0],
            Rect::new(0.0, 0.0, 6.0, 4.0),
        );
        let area: f64 = rects.iter().map(|r| r.width * r.height).sum();
        assert!((area - 24.0).abs() < 1e-9);
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                let overlap_w = a.right().min(b.right()) - a.x.max(b.x);
                let overlap_h = a.bottom().min(b.bottom()) - a.y.max(b.y);
                assert!(overlap_w <= 1e-9 || overlap_h <= 1e-9);
            }
        }
    }
}
