//! Quadrant charts (`quadrantChart`): AST, parser, and a 2x2 grid layout.

use std::collections::BTreeMap;

#[cfg(feature = "layout")]
use super::gantt::text_item;
#[cfg(feature = "layout")]
use crate::config::Config;
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::model::Role;
use crate::parse_util::lines_from;
#[cfg(feature = "layout")]
use crate::scene::{
    Anchor, CircleItem, Item, LineItem, Point, Rect, RectItem, Scene, TextItem, Units,
};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::{Label, str_cells};
use crate::text::{decode_entities, sanitize};

/// A point.
#[derive(Debug, Clone, PartialEq)]
pub struct QuadrantPoint {
    /// Label.
    pub label: String,
    /// X in 0..=1.
    pub x: f64,
    /// Y in 0..=1.
    pub y: f64,
    /// `:::class`.
    pub class: Option<String>,
    /// Inline styling (`radius`, `color`, `stroke-color`, `stroke-width`).
    pub style: BTreeMap<String, String>,
    /// Source span.
    pub span: Span,
}

/// A parsed quadrant chart.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QuadrantChart {
    /// `title`.
    pub title: Option<String>,
    /// `x-axis` left / right labels.
    pub x_axis: (Option<String>, Option<String>),
    /// `y-axis` bottom / top labels.
    pub y_axis: (Option<String>, Option<String>),
    /// `quadrant-1` .. `quadrant-4` labels (1 = top right, 2 = top left, 3 = bottom left,
    /// 4 = bottom right).
    pub quadrants: [Option<String>; 4],
    /// Points.
    pub points: Vec<QuadrantPoint>,
    /// `classDef name key: value, ...`.
    pub class_defs: BTreeMap<String, BTreeMap<String, String>>,
}

fn clean(text: &str) -> String {
    let text = text.trim();
    let text = text
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .unwrap_or(text);
    sanitize(&decode_entities(text))
}

fn axis(rest: &str) -> (Option<String>, Option<String>) {
    match rest.split_once("-->") {
        Some((a, b)) => (
            Some(clean(a)).filter(|s| !s.is_empty()),
            Some(clean(b)).filter(|s| !s.is_empty()),
        ),
        None => (Some(clean(rest)).filter(|s| !s.is_empty()), None),
    }
}

fn style_pairs(text: &str, span: Span) -> ParseResult<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let Some((key, value)) = part.split_once(':') else {
            return Err(ParseError::new(
                span,
                format!("expected `key: value` in point style, found `{part}`"),
            ));
        };
        let key = key.trim().to_string();
        if !matches!(
            key.as_str(),
            "radius" | "color" | "stroke-color" | "stroke-width"
        ) {
            return Err(
                ParseError::new(span, format!("unknown point style `{key}`"))
                    .with_help("use radius, color, stroke-color or stroke-width"),
            );
        }
        out.insert(key, value.trim().to_string());
    }
    Ok(out)
}

/// Parse a quadrant chart.
///
/// # Errors
/// Returns an error for unknown statements, malformed points, and coordinates outside 0..=1.
pub fn parse(pre: &Preprocessed) -> ParseResult<QuadrantChart> {
    let src = pre.body.as_str();
    let mut chart = QuadrantChart::default();
    for (span, line) in lines_from(src, pre.keyword_span.end) {
        let line = line.trim_end_matches(';').trim();
        let (keyword, rest) = line
            .split_once(char::is_whitespace)
            .map_or((line, ""), |(k, r)| (k, r.trim()));
        match keyword {
            "title" => chart.title = Some(clean(rest)),
            "x-axis" => chart.x_axis = axis(rest),
            "y-axis" => chart.y_axis = axis(rest),
            "quadrant-1" | "quadrant-2" | "quadrant-3" | "quadrant-4" => {
                let index = usize::from(keyword.as_bytes()[9] - b'1');
                chart.quadrants[index] = Some(clean(rest));
            }
            "classDef" => {
                let (name, styles) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                if name.is_empty() {
                    return Err(ParseError::new(span, "classDef needs a class name"));
                }
                chart
                    .class_defs
                    .insert(name.to_string(), style_pairs(styles, span)?);
            }
            _ => {
                let Some(open) = line.find('[') else {
                    return Err(ParseError::new(span, format!("unexpected `{line}`"))
                        .with_help("points are written as `Name: [0.3, 0.6]`"));
                };
                let Some(close) = line[open..].find(']').map(|i| open + i) else {
                    return Err(ParseError::new(
                        span,
                        "point coordinates are not closed with `]`",
                    ));
                };
                let head = line[..open].trim();
                let Some(head) = head.strip_suffix(':') else {
                    return Err(ParseError::new(
                        span,
                        "expected `:` before the point coordinates",
                    ));
                };
                let (name, class) = match head.split_once(":::") {
                    Some((name, class)) => (name, Some(class.trim().to_string())),
                    None => (head, None),
                };
                let coords: Vec<&str> = line[open + 1..close].split(',').map(str::trim).collect();
                let parse_coord = |text: &str| -> ParseResult<f64> {
                    let value: f64 = text
                        .parse()
                        .ok()
                        .filter(|v: &f64| v.is_finite())
                        .ok_or_else(|| {
                            ParseError::new(span, format!("`{text}` is not a number"))
                        })?;
                    if (0.0..=1.0).contains(&value) {
                        Ok(value)
                    } else {
                        Err(ParseError::new(
                            span,
                            format!("coordinate {text} is outside 0..1"),
                        ))
                    }
                };
                let [x, y] = coords.as_slice() else {
                    return Err(ParseError::new(
                        span,
                        "a point needs exactly two coordinates: [x, y]",
                    ));
                };
                let style = style_pairs(&line[close + 1..], span)?;
                chart.points.push(QuadrantPoint {
                    label: clean(name),
                    x: parse_coord(x)?,
                    y: parse_coord(y)?,
                    class,
                    style,
                    span,
                });
            }
        }
    }
    Ok(chart)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(chart: &QuadrantChart) -> usize {
    chart.points.len() + 4
}

#[cfg(feature = "layout")]
fn point_style(chart: &QuadrantChart, point: &QuadrantPoint) -> (f64, Style) {
    let mut merged = point
        .class
        .as_ref()
        .and_then(|c| chart.class_defs.get(c))
        .cloned()
        .unwrap_or_default();
    merged.extend(point.style.clone());
    let radius = merged
        .get("radius")
        .and_then(|r| r.trim_end_matches("px").parse::<f64>().ok())
        .unwrap_or(5.0)
        .clamp(1.0, 60.0);
    let mut css = Vec::new();
    if let Some(color) = merged.get("color") {
        css.push(format!("fill:{color}"));
    }
    if let Some(stroke) = merged.get("stroke-color") {
        css.push(format!("stroke:{stroke}"));
    }
    if let Some(width) = merged.get("stroke-width") {
        css.push(format!("stroke-width:{width}"));
    }
    (radius, Style::parse(&css.join(",")))
}

#[cfg(feature = "layout")]
/// Lay out a quadrant chart.
#[must_use]
pub fn layout(chart: &QuadrantChart, _config: &Config, metrics: &Metrics<'_>) -> Scene {
    if metrics.is_cells() {
        layout_cells(chart)
    } else {
        layout_pixels(chart, metrics)
    }
}

#[cfg(feature = "layout")]
const QUADRANT_ORIGIN: [(f64, f64); 4] = [(0.5, 0.0), (0.0, 0.0), (0.0, 0.5), (0.5, 0.5)];

#[cfg(feature = "layout")]
#[allow(clippy::too_many_lines)] // Background, labels, axes, points.
fn layout_pixels(chart: &QuadrantChart, metrics: &Metrics<'_>) -> Scene {
    let pad = metrics.diagram_pad.max(8.0);
    let size = 500.0;
    let y_label_w = [&chart.y_axis.0, &chart.y_axis.1]
        .into_iter()
        .flatten()
        .map(|t| metrics.text_width(t) * 0.8)
        .fold(0.0, f64::max);
    let left = pad + y_label_w + if y_label_w > 0.0 { 12.0 } else { 0.0 };
    let title_h = if chart.title.is_some() { 40.0 } else { 0.0 };
    let top = pad + title_h;
    let mut scene = Scene {
        units: metrics.units,
        ..Scene::default()
    };
    let has_points = !chart.points.is_empty();
    for (index, label) in chart.quadrants.iter().enumerate() {
        let (ox, oy) = QUADRANT_ORIGIN[index];
        let rect = Rect::new(
            ox.mul_add(size, left),
            oy.mul_add(size, top),
            size / 2.0,
            size / 2.0,
        );
        scene.items.push(Item::Rect(RectItem {
            rect,
            role: Role::SeriesBackground(u8::try_from(index).unwrap_or(0)),
            ..RectItem::default()
        }));
        if let Some(label) = label {
            let y = if has_points {
                rect.y + 20.0
            } else {
                rect.y + rect.height / 2.0
            };
            scene.items.push(Item::Text(TextItem {
                pos: Point::new(rect.x + rect.width / 2.0, y),
                anchor: Anchor::Middle,
                label: Label::plain(label),
                role: Role::Text,
                scale: 1.0,
                bold: true,
                ..TextItem::default()
            }));
        }
    }
    let mid = Point::new(left + size / 2.0, top + size / 2.0);
    for (from, to) in [
        (Point::new(left, mid.y), Point::new(left + size, mid.y)),
        (Point::new(mid.x, top), Point::new(mid.x, top + size)),
    ] {
        scene.items.push(Item::Line(LineItem {
            from,
            to,
            role: Role::Axis,
            ..LineItem::default()
        }));
    }
    scene.items.push(Item::Rect(RectItem {
        rect: Rect::new(left, top, size, size),
        role: Role::Axis,
        outline_only: true,
        ..RectItem::default()
    }));
    let axis_label = |text: &str, pos: Point, anchor: Anchor| {
        Item::Text(TextItem {
            pos,
            anchor,
            label: Label::plain(text),
            role: Role::Text,
            scale: 0.8,
            ..TextItem::default()
        })
    };
    if let Some(text) = &chart.x_axis.0 {
        let x = if chart.x_axis.1.is_some() {
            left + size / 4.0
        } else {
            mid.x
        };
        scene.items.push(axis_label(
            text,
            Point::new(x, top + size + 16.0),
            Anchor::Middle,
        ));
    }
    if let Some(text) = &chart.x_axis.1 {
        scene.items.push(axis_label(
            text,
            Point::new(size.mul_add(0.75, left), top + size + 16.0),
            Anchor::Middle,
        ));
    }
    if let Some(text) = &chart.y_axis.0 {
        let y = if chart.y_axis.1.is_some() {
            size.mul_add(0.75, top)
        } else {
            mid.y
        };
        scene
            .items
            .push(axis_label(text, Point::new(left - 8.0, y), Anchor::End));
    }
    if let Some(text) = &chart.y_axis.1 {
        scene.items.push(axis_label(
            text,
            Point::new(left - 8.0, top + size / 4.0),
            Anchor::End,
        ));
    }
    let mut right = left + size;
    for point in &chart.points {
        let (radius, style) = point_style(chart, point);
        let center = Point::new(
            point.x.mul_add(size, left),
            (1.0 - point.y).mul_add(size, top),
        );
        scene.items.push(Item::Circle(CircleItem {
            center,
            radius,
            role: Role::Series(3),
            style,
            label: None,
        }));
        let label_x = center.x;
        right = right.max(metrics.text_width(&point.label).mul_add(0.4, label_x));
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(label_x, center.y + radius + 10.0),
            anchor: Anchor::Middle,
            label: Label::plain(&point.label),
            role: Role::Text,
            scale: 0.75,
            ..TextItem::default()
        }));
    }
    scene.width = right + pad;
    scene.height = top + size + 32.0 + pad;
    if let Some(title) = &chart.title {
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(left + size / 2.0, pad + title_h / 2.0),
            anchor: Anchor::Middle,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.1,
            bold: true,
            ..TextItem::default()
        }));
    }
    scene
}

#[allow(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)] // Small cell counts.
#[cfg(feature = "layout")]
fn layout_cells(chart: &QuadrantChart) -> Scene {
    let width: f64 = 56.0;
    let height: f64 = 20.0;
    let y_label_w = [&chart.y_axis.0, &chart.y_axis.1]
        .into_iter()
        .flatten()
        .map(|t| str_cells(t))
        .max()
        .unwrap_or(0) as f64;
    let left = if y_label_w > 0.0 {
        y_label_w + 1.0
    } else {
        0.0
    };
    let mut top = 0.0;
    let mut scene = Scene {
        units: Units::Cells,
        ..Scene::default()
    };
    if let Some(title) = &chart.title {
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(left + width / 2.0, 0.5),
            anchor: Anchor::Middle,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        top = 2.0;
    }
    let (right, bottom) = (left + width - 1.0, top + height - 1.0);
    let mid_x = left + (width / 2.0).floor();
    let mid_y = top + (height / 2.0).floor();
    scene.items.push(Item::Rect(RectItem {
        rect: Rect::new(left, top, width, height),
        role: Role::Axis,
        outline_only: true,
        ..RectItem::default()
    }));
    for (from, to) in [
        (Point::new(left, mid_y), Point::new(right, mid_y)),
        (Point::new(mid_x, top), Point::new(mid_x, bottom)),
    ] {
        scene.items.push(Item::Line(LineItem {
            from,
            to,
            role: Role::Axis,
            ..LineItem::default()
        }));
    }
    let centers = [
        (f64::midpoint(mid_x, right), top + 1.5),
        (f64::midpoint(left, mid_x), top + 1.5),
        (f64::midpoint(left, mid_x), mid_y + 1.5),
        (f64::midpoint(mid_x, right), mid_y + 1.5),
    ];
    for (index, label) in chart.quadrants.iter().enumerate() {
        if let Some(label) = label {
            let text = super::gantt::truncate(label, (width / 2.0) as usize - 3);
            scene.items.push(Item::Text(TextItem {
                pos: Point::new(centers[index].0 + 0.5, centers[index].1),
                anchor: Anchor::Middle,
                label: Label::plain(&text),
                role: Role::Series(u8::try_from(index).unwrap_or(0)),
                scale: 1.0,
                bold: true,
                ..TextItem::default()
            }));
        }
    }
    let mut max_right = left + width;
    for point in &chart.points {
        let x = point.x.mul_add(width - 3.0, left + 1.0).floor();
        let y = (1.0 - point.y).mul_add(height - 3.0, top + 1.0).floor();
        let (_, style) = point_style(chart, point);
        scene.items.push(Item::Circle(CircleItem {
            center: Point::new(x, y),
            radius: 0.5,
            role: Role::Series(3),
            style,
            label: None,
        }));
        let room = right - x - 2.0;
        let label_w = str_cells(&point.label) as f64;
        if label_w <= room {
            scene.items.push(text_item(
                x + 2.0,
                y + 0.5,
                Anchor::Start,
                &point.label,
                Role::Text,
            ));
        } else {
            scene.items.push(text_item(
                x - 1.0,
                y + 0.5,
                Anchor::End,
                &point.label,
                Role::Text,
            ));
        }
        max_right = max_right.max(x + 2.0 + label_w.min(room.max(0.0)));
    }
    let x_row = bottom + 1.5;
    match (&chart.x_axis.0, &chart.x_axis.1) {
        (Some(a), Some(b)) => {
            scene
                .items
                .push(text_item(left, x_row, Anchor::Start, a, Role::MutedText));
            scene.items.push(text_item(
                right + 1.0,
                x_row,
                Anchor::End,
                &format!("{b} →"),
                Role::MutedText,
            ));
        }
        (Some(a), None) => scene.items.push(text_item(
            left + width / 2.0,
            x_row,
            Anchor::Middle,
            a,
            Role::MutedText,
        )),
        _ => {}
    }
    match (&chart.y_axis.0, &chart.y_axis.1) {
        (Some(a), Some(b)) => {
            scene
                .items
                .push(text_item(0.0, top + 0.5, Anchor::Start, b, Role::MutedText));
            scene.items.push(text_item(
                0.0,
                bottom + 0.5,
                Anchor::Start,
                a,
                Role::MutedText,
            ));
        }
        (Some(a), None) => scene.items.push(text_item(
            0.0,
            mid_y + 0.5,
            Anchor::Start,
            a,
            Role::MutedText,
        )),
        _ => {}
    }
    scene.width = max_right + 1.0;
    scene.height = bottom + 2.0;
    scene
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn chart(source: &str) -> ParseResult<QuadrantChart> {
        parse(&preprocess(source).unwrap())
    }

    #[cfg(feature = "layout")]
    #[test]
    fn parses_doc_example() {
        let c = chart(
            "quadrantChart\n title Reach\n x-axis Low Reach --> High Reach\n y-axis Low Engagement\n quadrant-1 We should expand\n Campaign A: [0.3, 0.6]\n Point A:::class1: [0.9, 0.0] radius: 12\n classDef class1 color: #109060, radius : 25\n",
        )
        .unwrap();
        assert_eq!(
            c.x_axis,
            (Some("Low Reach".into()), Some("High Reach".into()))
        );
        assert_eq!(c.y_axis, (Some("Low Engagement".into()), None));
        assert_eq!(c.quadrants[0].as_deref(), Some("We should expand"));
        assert_eq!(c.points.len(), 2);
        assert_eq!(c.points[1].class.as_deref(), Some("class1"));
        let (radius, style) = point_style(&c, &c.points[1]);
        assert!((radius - 12.0).abs() < 1e-9);
        assert_eq!(style.get("fill"), Some("#109060"));
    }

    #[test]
    fn rejects_bad_points() {
        assert!(
            chart("quadrantChart\n A: [1.5, 0.2]")
                .unwrap_err()
                .message
                .contains("outside")
        );
        assert!(
            chart("quadrantChart\n A: [0.5]")
                .unwrap_err()
                .message
                .contains("two coordinates")
        );
        assert!(chart("quadrantChart\n A [0.5, 0.5]").is_err());
        assert!(
            chart("quadrantChart\n A: [0.5, 0.5] size: 3")
                .unwrap_err()
                .message
                .contains("unknown point style")
        );
    }
}
