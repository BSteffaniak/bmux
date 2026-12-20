//! Pie charts (`pie`): AST, parser, and layout (wedges and a legend in pixels, a bar chart in
//! cells).

#[cfg(feature = "layout")]
use super::gantt::{text_item, truncate};
#[cfg(feature = "layout")]
use crate::config::{Config, ConfigValue};
use crate::error::{ParseError, ParseResult, Span};
#[cfg(feature = "layout")]
use crate::geometry::{PI, cosine, sine};
#[cfg(feature = "layout")]
use crate::layout::Metrics;
#[cfg(feature = "layout")]
use crate::model::Role;
use crate::parse_util::lines_from;
#[cfg(feature = "layout")]
use crate::render::theme::Theme;
#[cfg(feature = "layout")]
use crate::scene::{Anchor, Item, Point, Rect, RectItem, Scene, TextItem, Units, WedgeItem};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::{Label, str_cells};
use crate::text::{decode_entities, sanitize};

/// One slice.
#[derive(Debug, Clone, PartialEq)]
pub struct Slice {
    /// Label.
    pub label: String,
    /// Value (non-negative).
    pub value: f64,
    /// Source span.
    pub span: Span,
}

/// A parsed pie chart.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pie {
    /// `title`.
    pub title: Option<String>,
    /// `showData`.
    pub show_data: bool,
    /// Slices in source order.
    pub slices: Vec<Slice>,
}

impl Pie {
    /// Sum of all values.
    #[must_use]
    pub fn total(&self) -> f64 {
        self.slices.iter().map(|s| s.value).sum()
    }
}

/// Format a number compactly: up to two decimals, trailing zeros trimmed.
pub(crate) fn format_number(value: f64) -> String {
    let rounded = (value * 100.0).round() / 100.0;
    let mut text = format!("{rounded:.2}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text == "-0" { "0".into() } else { text }
}

fn read_header(rest: &str, pie: &mut Pie) -> Option<String> {
    let mut rest = rest.trim();
    if let Some(after) = rest.strip_prefix("showData") {
        pie.show_data = true;
        rest = after.trim();
    }
    if let Some(after) = rest.strip_prefix("title") {
        pie.title = Some(sanitize(&decode_entities(after.trim())));
        return None;
    }
    (!rest.is_empty()).then(|| rest.to_string())
}

/// Parse a pie chart.
///
/// # Errors
/// Returns an error for malformed slices, negative or non-numeric values, duplicate labels, and
/// unknown statements.
pub fn parse(pre: &Preprocessed) -> ParseResult<Pie> {
    let src = pre.body.as_str();
    let mut pie = Pie::default();
    let line_end = src[pre.keyword_span.end..]
        .find('\n')
        .map_or(src.len(), |i| pre.keyword_span.end + i);
    if let Some(extra) = read_header(&src[pre.keyword_span.end..line_end], &mut pie) {
        return Err(ParseError::new(
            Span::new(pre.keyword_span.end, line_end),
            format!("unexpected `{extra}` after pie"),
        )
        .with_help("the header may contain `showData` and `title ...`"));
    }
    for (span, line) in lines_from(src, line_end) {
        let line = line.trim_end_matches(';').trim();
        if line == "showData" {
            pie.show_data = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("title")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            pie.title = Some(sanitize(&decode_entities(rest.trim())));
            continue;
        }
        if !line.starts_with('"') {
            return Err(ParseError::new(span, format!("unexpected `{line}`"))
                .with_help("slices are written as \"Label\" : 42"));
        }
        let Some(close) = line[1..].find('"') else {
            return Err(ParseError::new(span, "slice label is not closed with `\"`"));
        };
        let label = sanitize(&decode_entities(&line[1..=close]));
        let rest = line[close + 2..].trim();
        let Some(value_text) = rest.strip_prefix(':') else {
            return Err(ParseError::new(
                span,
                format!("expected `:` and a value after \"{label}\""),
            ));
        };
        let value_text = value_text.trim();
        let value: f64 = value_text
            .parse()
            .ok()
            .filter(|v: &f64| v.is_finite())
            .ok_or_else(|| ParseError::new(span, format!("`{value_text}` is not a number")))?;
        if value < 0.0 {
            return Err(ParseError::new(
                span,
                format!("slice \"{label}\" has a negative value ({value_text})"),
            )
            .with_help("pie values must be zero or positive"));
        }
        if pie.slices.iter().any(|s| s.label == label) {
            return Err(ParseError::new(
                span,
                format!("duplicate slice label \"{label}\""),
            ));
        }
        pie.slices.push(Slice { label, value, span });
    }
    Ok(pie)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(pie: &Pie) -> usize {
    pie.slices.len()
}

#[cfg(feature = "layout")]
fn series(index: usize) -> u8 {
    u8::try_from(index % 12).unwrap_or(0)
}

#[cfg(feature = "layout")]
/// Lay out a pie chart.
#[must_use]
pub fn layout(pie: &Pie, config: &Config, metrics: &Metrics<'_>) -> Scene {
    if metrics.is_cells() {
        layout_cells(pie, config)
    } else {
        layout_pixels(pie, config, metrics)
    }
}

#[cfg(feature = "layout")]
#[allow(clippy::too_many_lines)] // Wedges, labels, legend, title.
fn layout_pixels(pie: &Pie, config: &Config, metrics: &Metrics<'_>) -> Scene {
    let pad = metrics.diagram_pad.max(8.0);
    let radius = 185.0;
    let title_h = if pie.title.is_some() { 40.0 } else { 0.0 };
    let center = Point::new(pad + 20.0 + radius, pad + title_h + radius + 10.0);
    let total = pie.total();
    let text_position = config
        .raw
        .get("pie")
        .and_then(|p| p.get("textPosition"))
        .and_then(ConfigValue::as_f64)
        .unwrap_or(0.75)
        .clamp(0.0, 1.0);
    let mut scene = Scene {
        units: metrics.units,
        ..Scene::default()
    };
    // Wedges largest first, clockwise from 12 o'clock (as d3.pie sorts).
    let mut order: Vec<usize> = (0..pie.slices.len())
        .filter(|&i| pie.slices[i].value > 0.0)
        .collect();
    order.sort_by(|&a, &b| {
        pie.slices[b]
            .value
            .total_cmp(&pie.slices[a].value)
            .then(a.cmp(&b))
    });
    let mut angle = 0.0;
    let mut labels = Vec::new();
    for &i in &order {
        let share = if total > 0.0 {
            pie.slices[i].value / total
        } else {
            0.0
        };
        let sweep = share * 2.0 * PI;
        scene.items.push(Item::Wedge(WedgeItem {
            center,
            radius,
            start: angle,
            end: angle + sweep,
            role: Role::Series(series(i)),
        }));
        if share >= 0.02 {
            let mid = angle + sweep / 2.0;
            let r = radius * text_position;
            labels.push((
                Point::new(
                    r.mul_add(sine(mid), center.x),
                    r.mul_add(-cosine(mid), center.y),
                ),
                format!("{:.0}%", share * 100.0),
                i,
            ));
        }
        angle += sweep;
    }
    for (pos, text, i) in labels {
        scene.items.push(Item::Text(TextItem {
            pos,
            anchor: Anchor::Middle,
            label: Label::plain(&text),
            role: Role::Series(series(i)),
            scale: 0.9,
            ..TextItem::default()
        }));
    }
    // Legend.
    let legend_x = center.x + radius + 40.0;
    let row = 22.0;
    #[allow(clippy::cast_precision_loss)] // Slice counts are small.
    let legend_top = center.y - pie.slices.len() as f64 * row / 2.0;
    let mut legend_right: f64 = legend_x;
    for (i, slice) in pie.slices.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)] // Slice counts are small.
        let y = (i as f64).mul_add(row, legend_top);
        scene.items.push(Item::Rect(RectItem {
            rect: Rect::new(legend_x, y + 2.0, 18.0, 18.0),
            role: Role::Series(series(i)),
            ..RectItem::default()
        }));
        let text = if pie.show_data {
            format!("{} [{}]", slice.label, format_number(slice.value))
        } else {
            slice.label.clone()
        };
        legend_right = legend_right.max(legend_x + 26.0 + metrics.text_width(&text));
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(legend_x + 26.0, y + 11.0),
            anchor: Anchor::Start,
            label: Label::plain(&text),
            role: Role::Text,
            scale: 1.0,
            ..TextItem::default()
        }));
    }
    scene.width = legend_right + pad + 10.0;
    scene.height = center.y + radius + 10.0 + pad;
    if let Some(title) = &pie.title {
        scene.width = scene
            .width
            .max(2.0f64.mul_add(pad, metrics.text_width(title) * 1.2));
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(scene.width / 2.0, pad + title_h / 2.0),
            anchor: Anchor::Middle,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.2,
            bold: true,
            ..TextItem::default()
        }));
    }
    scene
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)] // Small cell counts.
#[cfg(feature = "layout")]
fn layout_cells(pie: &Pie, config: &Config) -> Scene {
    let theme = Theme::from_config(config);
    let total = pie.total();
    let label_w = pie
        .slices
        .iter()
        .map(|s| str_cells(&s.label))
        .max()
        .unwrap_or(0)
        .min(30);
    let bar_x = (label_w + 3) as f64;
    let bar_max = 40.0;
    let mut scene = Scene {
        units: Units::Cells,
        ..Scene::default()
    };
    let mut y = 0.0;
    let mut width: f64 = bar_x + bar_max;
    if let Some(title) = &pie.title {
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(0.0, 0.5),
            anchor: Anchor::Start,
            label: Label::plain(title),
            role: Role::Title,
            scale: 1.0,
            bold: true,
            ..TextItem::default()
        }));
        width = width.max(str_cells(title) as f64);
        y += 2.0;
    }
    for (i, slice) in pie.slices.iter().enumerate() {
        let share = if total > 0.0 {
            slice.value / total
        } else {
            0.0
        };
        let color = Style::parse(&format!("color:{}", theme.series(series(i)).hex()));
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(0.0, y + 0.5),
            anchor: Anchor::Start,
            label: Label::plain("■"),
            role: Role::Text,
            style: color,
            scale: 1.0,
            ..TextItem::default()
        }));
        scene.items.push(text_item(
            2.0,
            y + 0.5,
            Anchor::Start,
            &truncate(&slice.label, label_w),
            Role::Text,
        ));
        let cells = (share * bar_max).round();
        if cells >= 1.0 {
            scene.items.push(Item::Rect(RectItem {
                rect: Rect::new(bar_x, y, cells, 1.0),
                role: Role::Series(series(i)),
                ..RectItem::default()
            }));
        }
        let value = if pie.show_data {
            format!("{} ({:.1}%)", format_number(slice.value), share * 100.0)
        } else {
            format!("{:.1}%", share * 100.0)
        };
        let value_x = bar_x + cells.max(0.0) + 1.0;
        width = width.max(value_x + str_cells(&value) as f64);
        scene.items.push(text_item(
            value_x,
            y + 0.5,
            Anchor::Start,
            &value,
            Role::MutedText,
        ));
        y += 1.0;
    }
    scene.width = width + 1.0;
    scene.height = y.max(1.0);
    scene
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn pie(source: &str) -> ParseResult<Pie> {
        parse(&preprocess(source).unwrap())
    }

    #[test]
    fn parses_header_and_slices() {
        let p = pie("pie showData title Key elements\n  \"Calcium\" : 42.96\n  \"Potassium\" : 50.05\n  \"Iron\" : 5\n").unwrap();
        assert!(p.show_data);
        assert_eq!(p.title.as_deref(), Some("Key elements"));
        assert_eq!(p.slices.len(), 3);
        assert!((p.total() - 98.01).abs() < 1e-9);
        let p = pie("pie\n title Pets\n \"Dogs\" : 386\n").unwrap();
        assert_eq!(p.title.as_deref(), Some("Pets"));
        assert_eq!(format_number(42.960), "42.96");
        assert_eq!(format_number(5.0), "5");
    }

    #[test]
    fn rejects_bad_values() {
        assert!(
            pie("pie\n \"A\" : -1")
                .unwrap_err()
                .message
                .contains("negative")
        );
        assert!(
            pie("pie\n \"A\" : lots")
                .unwrap_err()
                .message
                .contains("not a number")
        );
        assert!(
            pie("pie\n \"A\" : 1\n \"A\" : 2")
                .unwrap_err()
                .message
                .contains("duplicate")
        );
        assert!(pie("pie\n A : 1").is_err());
    }
}
