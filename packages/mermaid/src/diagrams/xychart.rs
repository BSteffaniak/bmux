//! XY charts (`xychart-beta`): AST, parser, and a bar / line plot layout with axes.

#[cfg(feature = "layout")]
use super::gantt::{text_item, truncate};
use super::pie::format_number;
#[cfg(feature = "layout")]
use crate::config::Config;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::model::LineKind;
#[cfg(feature = "layout")]
use crate::model::Role;
use crate::parse_util::lines_from;
#[cfg(feature = "layout")]
use crate::render::theme::Theme;
#[cfg(feature = "layout")]
use crate::scene::{
    Anchor, Item, LineItem, Point, PolylineItem, Rect, RectItem, Scene, TextItem, Units,
};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::{Label, str_cells};
use crate::text::{decode_entities, sanitize};

/// The x axis.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum XAxis {
    /// Not given: categories are 1..=n.
    #[default]
    Auto,
    /// `[a, b, c]`.
    Categories(Vec<String>),
    /// `min --> max`.
    Range(f64, f64),
}

/// Series kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeriesKind {
    /// `bar`.
    Bar,
    /// `line`.
    Line,
}

/// A data series.
#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    /// Kind.
    pub kind: SeriesKind,
    /// Optional name.
    pub name: Option<String>,
    /// Values.
    pub values: Vec<f64>,
    /// Source span.
    pub span: Span,
}

/// A parsed XY chart.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct XyChart {
    /// `xychart-beta horizontal`.
    pub horizontal: bool,
    /// `title`.
    pub title: Option<String>,
    /// x-axis title.
    pub x_title: Option<String>,
    /// x-axis data.
    pub x_axis: XAxis,
    /// y-axis title.
    pub y_title: Option<String>,
    /// y-axis range.
    pub y_range: Option<(f64, f64)>,
    /// Series in order.
    pub series: Vec<Series>,
}

fn clean(text: &str) -> String {
    let text = text.trim();
    let text = text
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .unwrap_or(text);
    sanitize(&decode_entities(text))
}

/// Split off a leading (possibly quoted) title; returns (title, rest).
fn take_title(text: &str) -> (Option<String>, &str) {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('"')
        && let Some(close) = rest.find('"')
    {
        return (Some(clean(&rest[..close])), rest[close + 1..].trim());
    }
    let stop = text
        .find(|c: char| c == '[' || c.is_ascii_digit() || c == '-' || c == '.')
        .unwrap_or(text.len());
    let title = text[..stop].trim();
    (
        (!title.is_empty()).then(|| clean(title)),
        text[stop..].trim(),
    )
}

fn number(text: &str, span: Span) -> ParseResult<f64> {
    text.trim()
        .parse()
        .ok()
        .filter(|v: &f64| v.is_finite())
        .ok_or_else(|| ParseError::new(span, format!("`{}` is not a number", text.trim())))
}

fn range(text: &str, span: Span) -> ParseResult<(f64, f64)> {
    let Some((a, b)) = text.split_once("-->") else {
        return Err(ParseError::new(
            span,
            format!("expected `min --> max`, found `{text}`"),
        ));
    };
    let (min, max) = (number(a, span)?, number(b, span)?);
    if min >= max {
        return Err(ParseError::new(
            span,
            format!("axis range minimum {min} is not below maximum {max}"),
        ));
    }
    Ok((min, max))
}

fn list(text: &str, span: Span) -> ParseResult<Vec<String>> {
    let inner = text
        .trim()
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .ok_or_else(|| ParseError::new(span, "expected a list in `[ ... ]`"))?;
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in inner.chars() {
        match ch {
            '"' => quoted = !quoted,
            ',' if !quoted => items.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    items.push(current);
    Ok(items
        .into_iter()
        .map(|i| clean(&i))
        .filter(|i| !i.is_empty())
        .collect())
}

/// Parse an XY chart.
///
/// # Errors
/// Returns an error for unknown statements, malformed lists and ranges, and non-numeric data.
pub fn parse(pre: &Preprocessed) -> ParseResult<XyChart> {
    let src = pre.body.as_str();
    let mut chart = XyChart::default();
    let line_end = src[pre.keyword_span.end..]
        .find('\n')
        .map_or(src.len(), |i| pre.keyword_span.end + i);
    match src[pre.keyword_span.end..line_end].trim() {
        "" | "vertical" => {}
        "horizontal" => chart.horizontal = true,
        other => {
            return Err(ParseError::new(
                Span::new(pre.keyword_span.end, line_end),
                format!("unexpected `{other}`"),
            )
            .with_help("the header may only say `horizontal` or `vertical`"));
        }
    }
    for (span, line) in lines_from(src, line_end) {
        let line = line.trim_end_matches(';').trim();
        let (keyword, rest) = line
            .split_once(char::is_whitespace)
            .map_or((line, ""), |(k, r)| (k, r.trim()));
        match keyword {
            "title" => chart.title = Some(clean(rest)),
            "x-axis" => {
                let (title, rest) = take_title(rest);
                chart.x_title = title;
                if rest.starts_with('[') {
                    chart.x_axis = XAxis::Categories(list(rest, span)?);
                } else if !rest.is_empty() {
                    let (min, max) = range(rest, span)?;
                    chart.x_axis = XAxis::Range(min, max);
                }
            }
            "y-axis" => {
                let (title, rest) = take_title(rest);
                chart.y_title = title;
                if !rest.is_empty() {
                    chart.y_range = Some(range(rest, span)?);
                }
            }
            "bar" | "line" => {
                let (name, rest) = take_title(rest);
                let values = list(rest, span)?
                    .iter()
                    .map(|v| number(v, span))
                    .collect::<ParseResult<Vec<f64>>>()?;
                if values.is_empty() {
                    return Err(ParseError::new(
                        span,
                        format!("`{keyword}` needs at least one value"),
                    ));
                }
                chart.series.push(Series {
                    kind: if keyword == "bar" {
                        SeriesKind::Bar
                    } else {
                        SeriesKind::Line
                    },
                    name,
                    values,
                    span,
                });
            }
            _ => {
                return Err(ParseError::new(span, format!("unexpected `{line}`"))
                    .with_help("statements are title, x-axis, y-axis, bar and line"));
            }
        }
    }
    Ok(chart)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub fn element_count(chart: &XyChart) -> usize {
    chart.series.iter().map(|s| s.values.len()).sum::<usize>() + 1
}

impl XyChart {
    /// Category labels.
    #[must_use]
    pub fn categories(&self) -> Vec<String> {
        let count = self
            .series
            .iter()
            .map(|s| s.values.len())
            .max()
            .unwrap_or(0);
        match &self.x_axis {
            XAxis::Categories(c) => c.clone(),
            XAxis::Auto => (1..=count).map(|i| i.to_string()).collect(),
            XAxis::Range(min, max) => {
                #[allow(clippy::cast_precision_loss)] // Small counts.
                let step = if count > 1 {
                    (max - min) / (count - 1) as f64
                } else {
                    0.0
                };
                #[allow(clippy::cast_precision_loss)] // Small counts.
                (0..count)
                    .map(|i| format_number(step.mul_add(i as f64, *min)))
                    .collect()
            }
        }
    }

    /// The value range (explicit, or data with zero included for bars).
    #[must_use]
    pub fn value_range(&self) -> (f64, f64) {
        if let Some(range) = self.y_range {
            return range;
        }
        let values = self.series.iter().flat_map(|s| s.values.iter().copied());
        let (mut min, mut max) = values.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| {
            (a.min(v), b.max(v))
        });
        if !min.is_finite() {
            return (0.0, 1.0);
        }
        if self.series.iter().any(|s| s.kind == SeriesKind::Bar) {
            min = min.min(0.0);
            max = max.max(0.0);
        }
        if (max - min).abs() < 1e-12 {
            max = min + 1.0;
        }
        (min, max)
    }
}

#[cfg(feature = "layout")]
/// "Nice" ticks covering `[min, max]` with about `count` steps.
fn nice_ticks(min: f64, max: f64, count: usize) -> Vec<f64> {
    #[allow(clippy::cast_precision_loss)] // Small counts.
    let raw = (max - min) / count.max(1) as f64;
    if raw <= 0.0 || !raw.is_finite() {
        return vec![min];
    }
    let mut magnitude: f64 = 1.0;
    for _ in 0..400 {
        if magnitude * 10.0 > raw {
            break;
        }
        magnitude *= 10.0;
    }
    for _ in 0..400 {
        if magnitude <= raw {
            break;
        }
        magnitude /= 10.0;
    }
    let step = [1.0, 2.0, 2.5, 5.0, 10.0]
        .iter()
        .map(|m| m * magnitude)
        .find(|s| *s >= raw)
        .unwrap_or(10.0 * magnitude);
    let mut ticks = Vec::new();
    let mut tick = (min / step).ceil() * step;
    while tick <= step.mul_add(1e-9, max) && ticks.len() < 100 {
        ticks.push(if tick.abs() < step * 1e-9 { 0.0 } else { tick });
        tick += step;
    }
    ticks
}

#[cfg(feature = "layout")]
/// Lay out an XY chart.
#[must_use]
pub fn layout(chart: &XyChart, config: &Config, metrics: &Metrics<'_>) -> Scene {
    if metrics.is_cells() {
        layout_cells(chart, config)
    } else {
        layout_pixels(chart, metrics)
    }
}

#[cfg(feature = "layout")]
fn series_role(index: usize) -> Role {
    Role::Series(u8::try_from((index + 1) % 12).unwrap_or(0))
}

#[cfg(feature = "layout")]
/// Plot geometry: maps category index and value to scene coordinates.
struct Plot {
    rect: Rect,
    horizontal: bool,
    count: usize,
    min: f64,
    max: f64,
}

#[cfg(feature = "layout")]
impl Plot {
    #[allow(clippy::cast_precision_loss)] // Small counts.
    fn band(&self) -> f64 {
        (if self.horizontal {
            self.rect.height
        } else {
            self.rect.width
        }) / self.count.max(1) as f64
    }

    #[allow(clippy::cast_precision_loss)] // Small counts.
    fn category_center(&self, index: usize) -> f64 {
        let start = if self.horizontal {
            self.rect.y
        } else {
            self.rect.x
        };
        (index as f64 + 0.5).mul_add(self.band(), start)
    }

    fn value_pos(&self, value: f64) -> f64 {
        let t = ((value - self.min) / (self.max - self.min)).clamp(0.0, 1.0);
        if self.horizontal {
            t.mul_add(self.rect.width, self.rect.x)
        } else {
            t.mul_add(-self.rect.height, self.rect.bottom())
        }
    }

    fn point(&self, index: usize, value: f64) -> Point {
        if self.horizontal {
            Point::new(self.value_pos(value), self.category_center(index))
        } else {
            Point::new(self.category_center(index), self.value_pos(value))
        }
    }
}

#[cfg(feature = "layout")]
#[allow(clippy::too_many_lines, clippy::cast_precision_loss)] // Axes, grid, series; small counts.
fn layout_pixels(chart: &XyChart, metrics: &Metrics<'_>) -> Scene {
    let pad = metrics.diagram_pad.max(8.0);
    let scale = 0.8;
    let categories = chart.categories();
    let (min, max) = chart.value_range();
    let ticks = nice_ticks(min, max, 6);
    let title_h = if chart.title.is_some() { 40.0 } else { 0.0 };
    let value_label_w = ticks
        .iter()
        .map(|t| metrics.text_width(&format_number(*t)) * scale)
        .fold(0.0, f64::max);
    let category_w = categories
        .iter()
        .map(|c| metrics.text_width(c) * scale)
        .fold(0.0, f64::max);
    let (width, height) = (700.0, 500.0);
    let axis_title_h = 22.0;
    // Space on the left for the vertical axis labels, at the bottom for the horizontal ones.
    let (left_labels, bottom_labels) = if chart.horizontal {
        (category_w, 18.0)
    } else {
        (value_label_w, 18.0)
    };
    let left_title = if chart.horizontal {
        chart.x_title.is_some()
    } else {
        chart.y_title.is_some()
    };
    let bottom_title = if chart.horizontal {
        chart.y_title.is_some()
    } else {
        chart.x_title.is_some()
    };
    let left_title_text = if chart.horizontal {
        &chart.x_title
    } else {
        &chart.y_title
    };
    // The left title is drawn rotated, so it takes one line of width.
    let left_title_w = if left_title_text.is_some() {
        metrics.line_height() * scale
    } else {
        0.0
    };
    let left = pad + left_labels + 10.0 + if left_title { left_title_w + 10.0 } else { 0.0 };
    let top = pad + title_h + 10.0;
    let bottom = height - pad - bottom_labels - if bottom_title { axis_title_h } else { 0.0 };
    let plot = Plot {
        rect: Rect::new(left, top, width - pad - 10.0 - left, bottom - top),
        horizontal: chart.horizontal,
        count: categories.len().max(1),
        min,
        max,
    };
    let mut scene = Scene {
        units: metrics.units,
        ..Scene::default()
    };
    let r = plot.rect;
    let label = |text: &str, pos: Point, anchor: Anchor, role: Role| {
        Item::Text(TextItem {
            pos,
            anchor,
            label: Label::plain(text),
            role,
            scale,
            ..TextItem::default()
        })
    };
    // Value grid and labels.
    for &tick in &ticks {
        let at = plot.value_pos(tick);
        let (from, to, pos, anchor) = if chart.horizontal {
            (
                Point::new(at, r.y),
                Point::new(at, r.bottom()),
                Point::new(at, r.bottom() + 12.0),
                Anchor::Middle,
            )
        } else {
            (
                Point::new(r.x, at),
                Point::new(r.right(), at),
                Point::new(r.x - 6.0, at),
                Anchor::End,
            )
        };
        scene.items.push(Item::Line(LineItem {
            from,
            to,
            role: Role::Grid,
            ..LineItem::default()
        }));
        scene
            .items
            .push(label(&format_number(tick), pos, anchor, Role::MutedText));
    }
    // Category labels.
    for (index, category) in categories.iter().enumerate() {
        let at = plot.category_center(index);
        let (pos, anchor) = if chart.horizontal {
            (Point::new(r.x - 6.0, at), Anchor::End)
        } else {
            (Point::new(at, r.bottom() + 12.0), Anchor::Middle)
        };
        scene
            .items
            .push(label(category, pos, anchor, Role::MutedText));
    }
    // Axes.
    scene.items.push(Item::Line(LineItem {
        from: Point::new(r.x, r.y),
        to: Point::new(r.x, r.bottom()),
        role: Role::Axis,
        ..LineItem::default()
    }));
    scene.items.push(Item::Line(LineItem {
        from: Point::new(r.x, r.bottom()),
        to: Point::new(r.right(), r.bottom()),
        role: Role::Axis,
        ..LineItem::default()
    }));
    // Series: bars grouped side by side within each band, lines through band centres.
    let bars: Vec<usize> = (0..chart.series.len())
        .filter(|&i| chart.series[i].kind == SeriesKind::Bar)
        .collect();
    let band = plot.band();
    let group = band * 0.8;
    let bar_w = group / bars.len().max(1) as f64;
    let base = plot.value_pos(0.0f64.clamp(min, max));
    for (slot, &series_index) in bars.iter().enumerate() {
        for (index, &value) in chart.series[series_index]
            .values
            .iter()
            .enumerate()
            .take(plot.count)
        {
            let offset = (slot as f64).mul_add(bar_w, plot.category_center(index) - group / 2.0);
            let at = plot.value_pos(value);
            let rect = if chart.horizontal {
                Rect::new(at.min(base), offset, (at - base).abs(), bar_w)
            } else {
                Rect::new(offset, at.min(base), bar_w, (at - base).abs())
            };
            scene.items.push(Item::Rect(RectItem {
                rect,
                role: series_role(series_index),
                ..RectItem::default()
            }));
        }
    }
    for (series_index, series) in chart.series.iter().enumerate() {
        if series.kind != SeriesKind::Line {
            continue;
        }
        let points = series
            .values
            .iter()
            .take(plot.count)
            .enumerate()
            .map(|(i, &v)| plot.point(i, v))
            .collect();
        scene.items.push(Item::Polyline(PolylineItem {
            points,
            role: series_role(series_index),
            line: LineKind::Solid,
        }));
    }
    // Titles.
    if let Some(title) = &chart.title {
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(width / 2.0, pad + title_h / 2.0),
            anchor: Anchor::Middle,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.1,
            bold: true,
            ..TextItem::default()
        }));
    }
    let (left_text, bottom_text) = if chart.horizontal {
        (&chart.x_title, &chart.y_title)
    } else {
        (&chart.y_title, &chart.x_title)
    };
    if let Some(text) = bottom_text {
        scene.items.push(label(
            text,
            Point::new(r.x + r.width / 2.0, height - pad - axis_title_h / 2.0),
            Anchor::Middle,
            Role::Text,
        ));
    }
    if let Some(text) = left_text {
        // Rotated to read bottom to top, centred on the plot, as Mermaid draws it.
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(pad + left_title_w / 2.0, r.y + r.height / 2.0),
            anchor: Anchor::Middle,
            label: Label::plain(text),
            role: Role::Text,
            scale,
            rotate: -90.0,
            ..TextItem::default()
        }));
    }
    let legend: Vec<(usize, &String)> = chart
        .series
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.name.as_ref().map(|n| (i, n)))
        .collect();
    let mut extra_w: f64 = 0.0;
    for (row, (index, name)) in legend.iter().enumerate() {
        let y = (row as f64).mul_add(20.0, top);
        scene.items.push(Item::Rect(RectItem {
            rect: Rect::new(width - pad + 4.0, y, 12.0, 12.0),
            role: series_role(*index),
            ..RectItem::default()
        }));
        scene.items.push(label(
            name,
            Point::new(width - pad + 20.0, y + 6.0),
            Anchor::Start,
            Role::Text,
        ));
        extra_w = extra_w.max(metrics.text_width(name).mul_add(scale, 24.0));
    }
    scene.width = width + extra_w;
    scene.height = height;
    scene
}

#[allow(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)] // Small cell counts.
#[cfg(feature = "layout")]
fn layout_cells(chart: &XyChart, config: &Config) -> Scene {
    const EIGHTHS: [&str; 8] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇"];
    let theme = Theme::from_config(config);
    let categories = chart.categories();
    let count = categories.len().max(1);
    let (min, max) = chart.value_range();
    let ticks = nice_ticks(min, max, if chart.horizontal { 5 } else { 6 });
    let mut scene = Scene {
        units: Units::Cells,
        ..Scene::default()
    };
    let top = chart.title.as_ref().map_or(0.0, |title| {
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(0.0, 0.5),
            anchor: Anchor::Start,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        2.0
    });
    let value_label_w = ticks
        .iter()
        .map(|t| str_cells(&format_number(*t)))
        .max()
        .unwrap_or(1) as f64;
    let bars: Vec<usize> = (0..chart.series.len())
        .filter(|&i| chart.series[i].kind == SeriesKind::Bar)
        .collect();
    let glyph = |index: usize, text: &str, x: f64, y: f64| {
        Item::Text(TextItem {
            pos: Point::new(x, y + 0.5),
            anchor: Anchor::Start,
            label: Label::plain(text),
            role: Role::Text,
            style: Style::parse(&format!(
                "color:{}",
                theme
                    .series(u8::try_from((index + 1) % 12).unwrap_or(0))
                    .hex()
            )),
            scale: 1.0,
            ..TextItem::default()
        })
    };
    let mut width;
    let height;
    if chart.horizontal {
        // Categories down the left, values across.
        let label_w = categories
            .iter()
            .map(|c| str_cells(c))
            .max()
            .unwrap_or(1)
            .min(20) as f64;
        let rows_per = bars.len().max(1) as f64;
        let plot_x = label_w + 2.0;
        let plot_w = 50.0;
        let plot_h = count as f64 * (rows_per + 1.0);
        let plot = Plot {
            rect: Rect::new(plot_x, top, plot_w, plot_h),
            horizontal: true,
            count,
            min,
            max,
        };
        for (index, category) in categories.iter().enumerate() {
            let y = (index as f64).mul_add(rows_per + 1.0, top);
            scene.items.push(text_item(
                0.0,
                y + rows_per / 2.0,
                Anchor::Start,
                &truncate(category, label_w as usize),
                Role::MutedText,
            ));
            for (slot, &s) in bars.iter().enumerate() {
                let Some(&value) = chart.series[s].values.get(index) else {
                    continue;
                };
                let base = plot.value_pos(0.0f64.clamp(min, max)).floor();
                let end = plot.value_pos(value).floor();
                let row = y + slot as f64;
                let (x0, x1) = (base.min(end), base.max(end));
                if x1 > x0 {
                    scene.items.push(Item::Rect(RectItem {
                        rect: Rect::new(x0 + 1.0, row, x1 - x0, 1.0),
                        role: series_role(s),
                        ..RectItem::default()
                    }));
                }
                scene.items.push(text_item(
                    x1 + 2.0,
                    row + 0.5,
                    Anchor::Start,
                    &format_number(value),
                    Role::MutedText,
                ));
            }
        }
        for (s, series) in chart.series.iter().enumerate() {
            if series.kind != SeriesKind::Line {
                continue;
            }
            for (index, &value) in series.values.iter().enumerate().take(count) {
                let x = plot.value_pos(value).floor();
                let y = (index as f64).mul_add(rows_per + 1.0, top) + (rows_per / 2.0).floor();
                scene.items.push(glyph(s, "●", x, y));
            }
        }
        let axis_y = top + plot_h;
        scene.items.push(Item::Line(LineItem {
            from: Point::new(plot_x, top),
            to: Point::new(plot_x, axis_y),
            role: Role::Axis,
            ..LineItem::default()
        }));
        scene.items.push(Item::Line(LineItem {
            from: Point::new(plot_x, axis_y),
            to: Point::new(plot_x + plot_w + 1.0, axis_y),
            role: Role::Axis,
            ..LineItem::default()
        }));
        let mut last = f64::NEG_INFINITY;
        for &tick in &ticks {
            let x = plot.value_pos(tick).floor() + 1.0;
            let text = format_number(tick);
            let start = x - (str_cells(&text) as f64 / 2.0).floor();
            if start > last {
                scene.items.push(text_item(
                    start,
                    axis_y + 1.5,
                    Anchor::Start,
                    &text,
                    Role::MutedText,
                ));
                last = start + str_cells(&text) as f64;
            }
        }
        width = plot_x + plot_w + 10.0;
        height = axis_y + 2.0;
        if let Some(title) = &chart.y_title {
            scene.items.push(text_item(
                plot_x + plot_w / 2.0,
                axis_y + 2.5,
                Anchor::Middle,
                title,
                Role::Text,
            ));
        }
    } else {
        // Values up the left, categories across.
        let band = categories
            .iter()
            .map(|c| str_cells(c))
            .max()
            .unwrap_or(1)
            .clamp(3, 10) as f64
            + 1.0;
        let band = band.max((bars.len() as f64).mul_add(2.0, 1.0));
        let plot_x = value_label_w + 1.0;
        let plot_h = 14.0;
        let plot_w = band * count as f64;
        let plot = Plot {
            rect: Rect::new(plot_x + 1.0, top, plot_w, plot_h),
            horizontal: false,
            count,
            min,
            max,
        };
        let axis_y = top + plot_h;
        // Bars as columns of blocks, with eighth-block tops.
        let bar_w = ((band - 1.0) / bars.len().max(1) as f64).floor().max(1.0);
        for (slot, &s) in bars.iter().enumerate() {
            for (index, &value) in chart.series[s].values.iter().enumerate().take(count) {
                let x = (index as f64).mul_add(band, plot_x + 1.0)
                    + (slot as f64)
                        .mul_add(bar_w, bar_w.mul_add(-(bars.len() as f64), band - 1.0) / 2.0)
                        .floor();
                let t = ((value - min) / (max - min)).clamp(0.0, 1.0);
                let eighths = (t * plot_h * 8.0).round() as i64;
                let full = eighths / 8;
                let part = usize::try_from(eighths % 8).unwrap_or(0);
                let cells = "█".repeat(bar_w as usize);
                for k in 0..full {
                    scene
                        .items
                        .push(glyph(s, &cells, x, axis_y - 1.0 - k as f64));
                }
                if part > 0 {
                    scene.items.push(glyph(
                        s,
                        &EIGHTHS[part].repeat(bar_w as usize),
                        x,
                        axis_y - 1.0 - full as f64,
                    ));
                }
            }
        }
        for (s, series) in chart.series.iter().enumerate() {
            if series.kind != SeriesKind::Line {
                continue;
            }
            let points: Vec<Point> = series
                .values
                .iter()
                .take(count)
                .enumerate()
                .map(|(i, &v)| {
                    let p = plot.point(i, v);
                    Point::new(p.x.floor(), p.y.floor().min(axis_y - 1.0))
                })
                .collect();
            scene.items.push(Item::Polyline(PolylineItem {
                points,
                role: series_role(s),
                line: LineKind::Solid,
            }));
        }
        scene.items.push(Item::Line(LineItem {
            from: Point::new(plot_x, top),
            to: Point::new(plot_x, axis_y),
            role: Role::Axis,
            ..LineItem::default()
        }));
        scene.items.push(Item::Line(LineItem {
            from: Point::new(plot_x, axis_y),
            to: Point::new(plot_x + plot_w + 1.0, axis_y),
            role: Role::Axis,
            ..LineItem::default()
        }));
        let mut last = f64::INFINITY;
        for &tick in &ticks {
            let y = plot.value_pos(tick).floor().min(axis_y - 1.0);
            if y < last {
                scene.items.push(text_item(
                    plot_x - 1.0,
                    y + 0.5,
                    Anchor::End,
                    &format_number(tick),
                    Role::MutedText,
                ));
                last = y;
            }
        }
        for (index, category) in categories.iter().enumerate() {
            let center = (index as f64 + 0.5).mul_add(band, plot_x + 1.0);
            scene.items.push(text_item(
                center - 0.5,
                axis_y + 1.5,
                Anchor::Middle,
                &truncate(category, band as usize - 1),
                Role::MutedText,
            ));
        }
        width = plot_x + plot_w + 2.0;
        height = axis_y + 2.0;
        if let Some(title) = &chart.x_title {
            scene.items.push(text_item(
                plot_x + plot_w / 2.0,
                axis_y + 2.5,
                Anchor::Middle,
                title,
                Role::Text,
            ));
        }
    }
    let mut height = height
        + if chart.x_title.is_some() || chart.y_title.is_some() {
            1.0
        } else {
            0.0
        };
    let axis_title = if chart.horizontal {
        &chart.x_title
    } else {
        &chart.y_title
    };
    if let Some(title) = axis_title {
        scene.items.push(text_item(
            0.0,
            height + 0.5,
            Anchor::Start,
            &format!("↑ {title}"),
            Role::Text,
        ));
        height += 1.0;
        width = width.max(str_cells(title) as f64 + 2.0);
    }
    for (s, series) in chart.series.iter().enumerate() {
        let Some(name) = &series.name else { continue };
        let swatch = if series.kind == SeriesKind::Bar {
            "█"
        } else {
            "●"
        };
        scene.items.push(glyph(s, swatch, 0.0, height));
        scene.items.push(text_item(
            2.0,
            height + 0.5,
            Anchor::Start,
            name,
            Role::Text,
        ));
        width = width.max(str_cells(name) as f64 + 3.0);
        height += 1.0;
    }
    if let Some(title) = &chart.title {
        width = width.max(str_cells(title) as f64);
    }
    scene.width = width;
    scene.height = height;
    scene
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn chart(source: &str) -> ParseResult<XyChart> {
        parse(&preprocess(source).unwrap())
    }

    #[test]
    fn parses_doc_example() {
        let c = chart(
            "xychart-beta\n title \"Sales Revenue\"\n x-axis [jan, feb, \"mar\"]\n y-axis \"Revenue (in $)\" 4000 --> 11000\n bar [5000, 6000, 7500]\n line \"trend\" [5000, 6000, 7500]\n",
        )
        .unwrap();
        assert_eq!(c.title.as_deref(), Some("Sales Revenue"));
        assert_eq!(c.categories(), vec!["jan", "feb", "mar"]);
        assert_eq!(c.y_title.as_deref(), Some("Revenue (in $)"));
        assert_eq!(c.y_range, Some((4000.0, 11000.0)));
        assert_eq!(c.series[1].name.as_deref(), Some("trend"));
        let h = chart("xychart-beta horizontal\n x-axis \"x\" 1 --> 5\n line [1, 2, 3]").unwrap();
        assert!(h.horizontal);
        assert_eq!(h.categories(), vec!["1", "3", "5"]);
    }

    #[cfg(feature = "layout")]
    #[test]
    fn ticks_and_errors() {
        assert_eq!(
            nice_ticks(0.0, 10.0, 5),
            vec![0.0, 2.0, 4.0, 6.0, 8.0, 10.0]
        );
        assert!((nice_ticks(4000.0, 11000.0, 6)[0] - 4000.0).abs() < 1e-9);
        assert!(
            chart("xychart-beta\n bar [1, x]")
                .unwrap_err()
                .message
                .contains("not a number")
        );
        assert!(
            chart("xychart-beta\n y-axis 10 --> 1")
                .unwrap_err()
                .message
                .contains("not below")
        );
        assert!(chart("xychart-beta\n pie [1]").is_err());
        assert!(chart("xychart-beta sideways").is_err());
    }
}
