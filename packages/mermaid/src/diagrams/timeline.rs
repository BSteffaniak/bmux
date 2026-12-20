//! Timelines (`timeline`): AST, parser, and column (LR) or row (TD) layouts.
//!
//! Each time period is a column: the period box on top, a horizontal axis arrow under the
//! periods, and the period's events stacked below. Sections band their periods together and
//! share a colour.

#[cfg(feature = "layout")]
use crate::config::Config;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::model::{LineKind, Marker, NodeShape, Role};
use crate::parse_util::{after_keyword_line, lines_from};
#[cfg(feature = "layout")]
use crate::scene::{Anchor, EdgeItem, Item, LineItem, NodeItem, Point, Rect, Scene, TextItem};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
use crate::text::{Label, decode_entities, parse_label, sanitize};

/// A time period with its events.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Period {
    /// Period text (`2004`, `Q1`, ...).
    pub label: Label,
    /// Events, in order.
    pub events: Vec<Label>,
    /// Source span of the period line.
    pub span: Span,
}

/// A section (or the implicit section before the first `section`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Section {
    /// Section title; `None` for periods before any `section`.
    pub title: Option<Label>,
    /// Periods.
    pub periods: Vec<Period>,
}

/// A parsed timeline.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Timeline {
    /// `title`.
    pub title: Option<String>,
    /// Sections in order.
    pub sections: Vec<Section>,
    /// `timeline TD`: periods run top to bottom instead of left to right.
    pub vertical: bool,
}

impl Timeline {
    /// All periods in order.
    pub fn periods(&self) -> impl Iterator<Item = &Period> {
        self.sections.iter().flat_map(|s| s.periods.iter())
    }
}

/// Parse a timeline.
///
/// # Errors
/// Returns the first syntax error.
pub fn parse(pre: &Preprocessed) -> ParseResult<Timeline> {
    let src = pre.body.as_str();
    let start = after_keyword_line(src, pre.keyword_span.end);
    let mut timeline = Timeline::default();
    match src[pre.keyword_span.end..start].trim() {
        "" | "LR" => {}
        "TD" | "TB" => timeline.vertical = true,
        other => {
            let at = pre.keyword_span.end + src[pre.keyword_span.end..].find(other).unwrap_or(0);
            return Err(ParseError::new(
                Span::new(at, at + other.len()),
                format!("unexpected `{other}` after `timeline`"),
            )
            .with_help("only a direction (LR or TD) may follow the keyword"));
        }
    }
    for (span, line) in lines_from(src, start) {
        if let Some(rest) = keyword(line, "title") {
            timeline.title = Some(sanitize(&decode_entities(rest)));
        } else if let Some(rest) = keyword(line, "section") {
            timeline.sections.push(Section {
                title: Some(parse_label(rest, false)),
                periods: Vec::new(),
            });
        } else if let Some(rest) = line.strip_prefix(':') {
            let Some(period) = timeline
                .sections
                .last_mut()
                .and_then(|s| s.periods.last_mut())
            else {
                return Err(ParseError::new(span, "event without a time period")
                    .with_help("write `2004 : Facebook` before continuing with `: Google`"));
            };
            for event in rest.split(':') {
                let event = event.trim();
                if !event.is_empty() {
                    period.events.push(parse_label(event, false));
                }
            }
        } else {
            let mut parts = line.split(':');
            let label = parts.next().unwrap_or("").trim();
            if label.is_empty() {
                return Err(ParseError::new(span, "expected a time period"));
            }
            let events = parts
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .map(|e| parse_label(e, false))
                .collect();
            if timeline.sections.is_empty() {
                timeline.sections.push(Section::default());
            }
            if let Some(section) = timeline.sections.last_mut() {
                section.periods.push(Period {
                    label: parse_label(label, false),
                    events,
                    span,
                });
            }
        }
    }
    Ok(timeline)
}

fn keyword<'a>(line: &'a str, word: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(word)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

#[cfg(feature = "layout")]
/// Wrap a label's lines so none is wider than `max` (measured with `metrics`).
fn wrap(label: &Label, max: f64, metrics: &Metrics<'_>) -> Label {
    let mut out = Label::default();
    for line in label.plain_lines() {
        let mut current = String::new();
        for word in line.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if !current.is_empty() && metrics.text_width(&candidate) > max {
                out.lines.push(Label::plain(&current).lines.remove(0));
                current = word.to_string();
            } else {
                current = candidate;
            }
        }
        out.lines.push(Label::plain(&current).lines.remove(0));
    }
    out
}

#[cfg(feature = "layout")]
/// One period of a `timeline TD`: its box, its events (label, width, height) and row height.
struct Row {
    period: Label,
    period_h: f64,
    events: Vec<(Label, f64, f64)>,
    section: usize,
    height: f64,
}

#[cfg(feature = "layout")]
/// `timeline TD`: periods top to bottom along a downward axis, each period's events in a row
/// to the right of it, and sections as bands on the left spanning their periods.
#[allow(clippy::too_many_lines)] // Columns left to right, then rows.
fn layout_vertical(timeline: &Timeline, metrics: &Metrics<'_>) -> Scene {
    let cells = metrics.is_cells();
    let max_text = metrics.pick(150.0, 20.0);
    let pad_x = metrics.border.mul_add(2.0, metrics.pick(20.0, 2.0));
    let pad_y = metrics.border.mul_add(2.0, metrics.pick(16.0, 0.0));
    let gap = metrics.pick(16.0, 2.0);
    let row_gap = metrics.pick(16.0, 1.0);
    let axis_gap = metrics.pick(60.0, 6.0);
    let has_sections = timeline.sections.iter().any(|s| s.title.is_some());
    let color = |section: usize, row: usize| -> u8 {
        let index = if has_sections { section } else { row };
        u8::try_from(index % 12).unwrap_or(0)
    };
    let box_size = |label: &Label| {
        let (w, h) = metrics.label_size(label);
        let w = (w + pad_x).ceil();
        (w, h + pad_y)
    };
    let mut rows: Vec<Row> = Vec::new();
    let mut period_w: f64 = metrics.pick(120.0, 9.0);
    for (section, block) in timeline.sections.iter().enumerate() {
        for period in &block.periods {
            let label = wrap(&period.label, max_text, metrics);
            let (w, period_h) = box_size(&label);
            period_w = period_w.max(w);
            let events: Vec<(Label, f64, f64)> = period
                .events
                .iter()
                .map(|event| {
                    let label = wrap(event, max_text, metrics);
                    let (w, h) = box_size(&label);
                    (label, w, h)
                })
                .collect();
            let height = events.iter().map(|e| e.2).fold(period_h, f64::max);
            rows.push(Row {
                period: label,
                period_h,
                events,
                section,
                height,
            });
        }
    }
    let section_w = if has_sections {
        timeline
            .sections
            .iter()
            .filter_map(|s| s.title.as_ref())
            .map(|title| box_size(&wrap(title, max_text, metrics)).0)
            .fold(metrics.pick(100.0, 8.0), f64::max)
    } else {
        0.0
    };
    let mut items = Vec::new();
    let mut y = 0.0;
    let period_x = if has_sections { section_w + gap } else { 0.0 };
    let axis_x = if cells {
        period_x + period_w + (axis_gap / 2.0).floor()
    } else {
        period_x + period_w + axis_gap / 2.0
    };
    let events_x = period_x + period_w + axis_gap;
    let total_w = rows
        .iter()
        .map(|row| {
            #[allow(clippy::cast_precision_loss)] // Event counts are small.
            let gaps = row.events.len().saturating_sub(1) as f64;
            gap.mul_add(gaps, events_x + row.events.iter().map(|e| e.1).sum::<f64>())
        })
        .fold(events_x, f64::max);
    if let Some(title) = &timeline.title {
        let label = Label::plain(title);
        let (_, h) = metrics.label_size(&label);
        items.push(Item::Text(TextItem {
            pos: Point::new(
                if cells {
                    (total_w / 2.0).floor() + 0.5
                } else {
                    total_w / 2.0
                },
                h / 2.0,
            ),
            anchor: Anchor::Middle,
            label,
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        y += h + metrics.pick(20.0, 1.0);
    }
    let axis_top = y;
    y += metrics.pick(10.0, 1.0);
    let mut tops = Vec::with_capacity(rows.len());
    for row in &rows {
        tops.push(y);
        y += row.height + row_gap;
    }
    let bottom = y - row_gap;
    let mut boxes = Vec::new();
    let mut connectors = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let top = tops[index];
        let center = |h: f64| {
            if cells {
                top + ((row.height - h) / 2.0).floor()
            } else {
                top + (row.height - h) / 2.0
            }
        };
        let period_y = center(row.period_h);
        boxes.push(Item::Node(NodeItem {
            id: format!("period-{index}"),
            shape: NodeShape::Rect,
            rect: Rect::new(period_x, period_y, period_w, row.period_h),
            label: row.period.clone(),
            role: Role::Series(color(row.section, index)),
            ..NodeItem::default()
        }));
        let line_y = if cells {
            period_y + (row.period_h / 2.0).floor()
        } else {
            period_y + row.period_h / 2.0
        };
        let mut x = events_x;
        for (number, (label, w, h)) in row.events.iter().enumerate() {
            boxes.push(Item::Node(NodeItem {
                id: format!("event-{index}-{number}"),
                shape: NodeShape::RoundRect,
                rect: Rect::new(x, center(*h), *w, *h),
                label: label.clone(),
                role: Role::SeriesBackground(color(row.section, index)),
                ..NodeItem::default()
            }));
            x += w + gap;
        }
        let reach = if row.events.is_empty() {
            axis_x
        } else {
            x - gap - row.events.last().map_or(0.0, |e| e.1) + metrics.pick(4.0, 1.0)
        };
        connectors.push(Item::Line(LineItem {
            from: Point::new(period_x + period_w - metrics.border, line_y),
            to: Point::new(reach, line_y),
            line: LineKind::Dotted,
            role: Role::Lifeline,
            style: Style::default(),
        }));
    }
    if has_sections {
        for (section, block) in timeline.sections.iter().enumerate() {
            let members: Vec<usize> = (0..rows.len())
                .filter(|&r| rows[r].section == section)
                .collect();
            let (Some(&first), Some(&last), Some(title)) =
                (members.first(), members.last(), block.title.as_ref())
            else {
                continue;
            };
            let top = tops[first];
            let height = tops[last] + rows[last].height - top;
            items.push(Item::Node(NodeItem {
                id: format!("section-{section}"),
                shape: NodeShape::Rect,
                rect: Rect::new(0.0, top, section_w, height),
                label: wrap(title, section_w - pad_x, metrics),
                role: Role::Series(color(section, first)),
                ..NodeItem::default()
            }));
        }
    }
    items.extend(connectors);
    items.push(Item::Edge(EdgeItem {
        id: "axis".into(),
        points: vec![
            Point::new(axis_x, axis_top),
            Point::new(axis_x, bottom + metrics.pick(20.0, 2.0)),
        ],
        line: LineKind::Thick,
        end: Marker::Arrow,
        role: Role::Edge,
        vertical: true,
        ..EdgeItem::default()
    }));
    items.extend(boxes);
    let pad = metrics.diagram_pad;
    let mut scene = Scene {
        width: total_w + if cells { 1.0 } else { 0.0 },
        height: bottom + metrics.pick(24.0, 3.0),
        units: metrics.units,
        items,
        ..Scene::default()
    };
    scene.translate(pad, pad);
    scene.width = 2.0f64.mul_add(pad, scene.width);
    scene.height = 2.0f64.mul_add(pad, scene.height);
    scene
}

#[cfg(feature = "layout")]
struct Column {
    period: Label,
    events: Vec<Label>,
    section: usize,
    width: f64,
}

#[cfg(feature = "layout")]
/// Lay out a timeline.
#[must_use]
#[allow(clippy::too_many_lines)] // Rows top to bottom.
pub fn layout(timeline: &Timeline, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    if timeline.vertical {
        return layout_vertical(timeline, metrics);
    }
    let cells = metrics.is_cells();
    let max_text = metrics.pick(150.0, 20.0);
    let pad_x = metrics.border.mul_add(2.0, metrics.pick(20.0, 2.0));
    let pad_y = metrics.border.mul_add(2.0, metrics.pick(16.0, 0.0));
    let gap = metrics.pick(16.0, 2.0);
    let row_gap = metrics.pick(10.0, 0.0);
    let has_sections = timeline.sections.iter().any(|s| s.title.is_some());

    // Column widths from wrapped text.
    let mut columns: Vec<Column> = Vec::new();
    for (index, section) in timeline.sections.iter().enumerate() {
        for period in &section.periods {
            let period_label = wrap(&period.label, max_text, metrics);
            let events: Vec<Label> = period
                .events
                .iter()
                .map(|e| wrap(e, max_text, metrics))
                .collect();
            let mut width = metrics.label_size(&period_label).0;
            for event in &events {
                width = width.max(metrics.label_size(event).0);
            }
            let mut width = (width + pad_x).max(metrics.pick(150.0, 9.0));
            if cells && width.rem_euclid(2.0) < 0.5 {
                width += 1.0;
            }
            columns.push(Column {
                period: period_label,
                events,
                section: index,
                width,
            });
        }
    }
    let mut items = Vec::new();
    let mut y = 0.0;
    let mut x_positions = Vec::with_capacity(columns.len());
    let mut x = 0.0;
    for column in &columns {
        x_positions.push(x);
        x += column.width + gap;
    }
    let total_w = (x - gap).max(0.0);
    if let Some(title) = &timeline.title {
        let label = Label::plain(title);
        let (_, h) = metrics.label_size(&label);
        items.push(Item::Text(TextItem {
            pos: Point::new(
                if cells {
                    (total_w / 2.0).floor() + 0.5
                } else {
                    total_w / 2.0
                },
                h / 2.0,
            ),
            anchor: Anchor::Middle,
            label,
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        y += h + metrics.pick(20.0, 1.0);
    }
    let color = |section: usize, column: usize| -> u8 {
        let index = if has_sections { section } else { column };
        u8::try_from(index % 12).unwrap_or(0)
    };
    if has_sections {
        let mut height: f64 = 0.0;
        for section in &timeline.sections {
            if let Some(title) = &section.title {
                height = height.max(metrics.label_size(title).1);
            }
        }
        let height = height + pad_y;
        for (index, section) in timeline.sections.iter().enumerate() {
            let members: Vec<usize> = (0..columns.len())
                .filter(|&c| columns[c].section == index)
                .collect();
            let (Some(&first), Some(&last)) = (members.first(), members.last()) else {
                continue;
            };
            let Some(title) = &section.title else {
                continue;
            };
            let left = x_positions[first];
            let right = x_positions[last] + columns[last].width;
            items.push(Item::Node(NodeItem {
                id: format!("section-{index}"),
                shape: NodeShape::Rect,
                rect: Rect::new(left, y, right - left, height),
                label: wrap(title, right - left - pad_x, metrics),
                role: Role::Series(color(index, first)),
                ..NodeItem::default()
            }));
        }
        y += height + row_gap + metrics.pick(10.0, 1.0);
    }
    let period_h = columns
        .iter()
        .map(|c| metrics.label_size(&c.period).1)
        .fold(0.0, f64::max)
        + pad_y;
    let period_top = y;
    for (index, column) in columns.iter().enumerate() {
        items.push(Item::Node(NodeItem {
            id: format!("period-{index}"),
            shape: NodeShape::Rect,
            rect: Rect::new(x_positions[index], period_top, column.width, period_h),
            label: column.period.clone(),
            role: Role::Series(color(column.section, index)),
            ..NodeItem::default()
        }));
    }
    y = period_top + period_h + metrics.pick(20.0, 1.0);
    let axis_y = y;
    y += metrics.pick(20.0, 2.0);
    let mut bottom = axis_y;
    let mut event_items = Vec::new();
    let mut connectors = Vec::new();
    for (index, column) in columns.iter().enumerate() {
        let mut event_y = y;
        let mut last_top = y;
        for (number, event) in column.events.iter().enumerate() {
            let h = metrics.label_size(event).1 + pad_y;
            last_top = event_y;
            event_items.push(Item::Node(NodeItem {
                id: format!("event-{index}-{number}"),
                shape: NodeShape::RoundRect,
                rect: Rect::new(x_positions[index], event_y, column.width, h),
                label: event.clone(),
                role: Role::SeriesBackground(color(column.section, index)),
                ..NodeItem::default()
            }));
            event_y += h + metrics.pick(row_gap, 1.0);
        }
        let center = if cells {
            x_positions[index] + ((column.width - 1.0) / 2.0).floor()
        } else {
            x_positions[index] + column.width / 2.0
        };
        let last_bottom = event_y - metrics.pick(row_gap, 1.0);
        bottom = bottom.max(last_bottom);
        if !column.events.is_empty() {
            connectors.push(Item::Line(LineItem {
                from: Point::new(center, period_top + period_h - metrics.border),
                to: Point::new(center, last_top + metrics.pick(4.0, 0.0)),
                line: LineKind::Dotted,
                role: Role::Lifeline,
                style: Style::default(),
            }));
        }
    }
    items.extend(connectors);
    items.push(Item::Edge(EdgeItem {
        id: "axis".into(),
        points: vec![
            Point::new(0.0, axis_y),
            Point::new(total_w + metrics.pick(20.0, 2.0), axis_y),
        ],
        line: LineKind::Thick,
        end: Marker::Arrow,
        role: Role::Edge,
        ..EdgeItem::default()
    }));
    items.extend(event_items);
    let pad = metrics.diagram_pad;
    let mut scene = Scene {
        width: total_w + metrics.pick(24.0, 3.0),
        height: bottom + if cells { 1.0 } else { 0.0 },
        units: metrics.units,
        items,
        ..Scene::default()
    };
    scene.translate(pad, pad);
    scene.width = 2.0f64.mul_add(pad, scene.width);
    scene.height = 2.0f64.mul_add(pad, scene.height);
    scene
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub fn element_count(timeline: &Timeline) -> usize {
    timeline
        .periods()
        .map(|p| 1 + p.events.len())
        .sum::<usize>()
        + timeline.sections.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    #[test]
    fn periods_events_and_sections() {
        let t = parse(
            &preprocess("timeline\n  title History\n  2002 : LinkedIn\n  2004 : Facebook : Google\n       : Myspace\n  section Later\n  2006 : Twitter\n").unwrap(),
        )
        .unwrap();
        assert_eq!(t.title.as_deref(), Some("History"));
        assert_eq!(t.sections.len(), 2);
        let periods: Vec<&Period> = t.periods().collect();
        assert_eq!(periods.len(), 3);
        assert_eq!(periods[1].events.len(), 3);
        assert_eq!(t.sections[1].title.as_ref().unwrap().to_plain(), "Later");
    }

    #[test]
    fn errors() {
        let error = parse(&preprocess("timeline\n  : orphan\n").unwrap()).unwrap_err();
        assert!(error.message.contains("without a time period"));
        assert!(parse(&preprocess("timeline sideways\n 2001 : x").unwrap()).is_err());
    }

    #[cfg(feature = "layout")]
    #[test]
    fn columns_do_not_overlap() {
        let t = parse(&preprocess("timeline\n  2002 : LinkedIn\n  2004 : Facebook\n").unwrap())
            .unwrap();
        for metrics in [Metrics::pixels(), Metrics::cells()] {
            let scene = layout(&t, &Config::default(), &metrics);
            let nodes: Vec<_> = scene.nodes().collect();
            for (i, a) in nodes.iter().enumerate() {
                for b in &nodes[i + 1..] {
                    assert!(!a.rect.overlaps(&b.rect), "{:?} {:?}", a.rect, b.rect);
                }
            }
        }
    }
}
