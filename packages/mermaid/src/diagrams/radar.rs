//! Radar charts (`radar-beta` / `radar`): AST, parser, and layout (a polar chart in pixels, a
//! per-axis bar table in cells).

#[cfg(feature = "layout")]
use super::gantt::text_item;
#[cfg(feature = "layout")]
use super::pie::format_number;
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
use crate::scene::{
    Anchor, CircleItem, Item, LineItem, Point, PolygonItem, Rect, RectItem, Scene, TextItem, Units,
};
use crate::source::Preprocessed;
#[cfg(feature = "layout")]
use crate::style::Style;
#[cfg(feature = "layout")]
use crate::text::{Label, str_cells};
use crate::text::{decode_entities, sanitize};

/// An axis (a spoke of the chart).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadarAxis {
    /// Identifier used by `{id: value}` curves.
    pub id: String,
    /// Display label (the id when no `["Label"]` is given).
    pub label: String,
    /// Source span of the defining statement.
    pub span: Span,
}

/// A data series.
#[derive(Debug, Clone, PartialEq)]
pub struct RadarCurve {
    /// Identifier.
    pub id: String,
    /// Display label (the id when no `["Label"]` is given).
    pub label: String,
    /// One value per axis, in axis order (missing keyed values are 0).
    pub values: Vec<f64>,
    /// Source span of the defining statement.
    pub span: Span,
}

/// Graticule (background grid) shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Graticule {
    /// Concentric circles (the default).
    #[default]
    Circle,
    /// Concentric polygons through the axes.
    Polygon,
}

/// A parsed radar chart.
#[derive(Debug, Clone, PartialEq)]
pub struct Radar {
    /// `title`.
    pub title: Option<String>,
    /// Axes in order, clockwise from 12 o'clock.
    pub axes: Vec<RadarAxis>,
    /// Curves in order.
    pub curves: Vec<RadarCurve>,
    /// `max` (default: the largest value).
    pub max: Option<f64>,
    /// `min` (default 0).
    pub min: f64,
    /// `ticks`: number of graticule rings (default 5).
    pub ticks: usize,
    /// `graticule circle|polygon`.
    pub graticule: Graticule,
    /// `showLegend` (default true).
    pub show_legend: bool,
}

impl Default for Radar {
    fn default() -> Self {
        Self {
            title: None,
            axes: Vec::new(),
            curves: Vec::new(),
            max: None,
            min: 0.0,
            ticks: 5,
            graticule: Graticule::Circle,
            show_legend: true,
        }
    }
}

impl Radar {
    /// The scale's (min, max).
    #[must_use]
    pub fn range(&self) -> (f64, f64) {
        let max = self.max.unwrap_or_else(|| {
            self.curves
                .iter()
                .flat_map(|c| c.values.iter().copied())
                .fold(self.min, f64::max)
        });
        if max > self.min {
            (self.min, max)
        } else {
            (self.min, self.min + 1.0)
        }
    }
}

/// Read `id` or `id["Label"]` / `id[Label]` from the start of `text`; returns
/// (id, label, rest).
fn named<'a>(text: &'a str, span: Span, what: &str) -> ParseResult<(String, String, &'a str)> {
    let text = text.trim_start();
    let end = text
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(text.len());
    if end == 0 {
        return Err(ParseError::new(span, format!("expected a {what} id"))
            .with_help(format!("write `{what} id` or `{what} id[\"Label\"]`")));
    }
    let id = text[..end].to_string();
    let rest = &text[end..];
    if let Some(after) = rest.strip_prefix('[') {
        let Some(close) = after.find(']') else {
            return Err(ParseError::new(
                span,
                format!("the label of `{id}` is not closed with `]`"),
            ));
        };
        let raw = after[..close].trim();
        let raw = raw
            .strip_prefix('"')
            .and_then(|r| r.strip_suffix('"'))
            .unwrap_or(raw);
        let label = sanitize(&decode_entities(raw));
        return Ok((id, label, &after[close + 1..]));
    }
    let label = sanitize(&id);
    Ok((id, label, rest))
}

fn number(text: &str, span: Span) -> ParseResult<f64> {
    let text = text.trim();
    text.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| ParseError::new(span, format!("`{text}` is not a number")))
}

fn keyword<'a>(line: &'a str, word: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(word)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

/// Parse a radar chart.
///
/// # Errors
/// Returns an error for malformed axes, curves and options, curves with more values than
/// axes, and unknown axis ids.
#[allow(clippy::too_many_lines)] // One arm per statement.
pub fn parse(pre: &Preprocessed) -> ParseResult<Radar> {
    let src = pre.body.as_str();
    let mut radar = Radar::default();
    let line_end = src[pre.keyword_span.end..]
        .find('\n')
        .map_or(src.len(), |i| pre.keyword_span.end + i);
    let header = src[pre.keyword_span.end..line_end].trim();
    if !header.is_empty() {
        return Err(ParseError::new(
            Span::new(pre.keyword_span.end, line_end),
            format!("unexpected `{header}` after radar-beta"),
        ));
    }
    // Curves are resolved after all axes are known (keyed values may name later axes).
    let mut pending: Vec<(String, String, String, Span)> = Vec::new();
    for (span, line) in lines_from(src, line_end) {
        let line = line.trim_end_matches(';').trim();
        if let Some(rest) = keyword(line, "title") {
            radar.title = Some(sanitize(&decode_entities(rest)));
        } else if let Some(mut rest) = keyword(line, "axis") {
            loop {
                let (id, label, after) = named(rest, span, "axis")?;
                if radar.axes.iter().any(|a| a.id == id) {
                    return Err(ParseError::new(span, format!("duplicate axis `{id}`")));
                }
                radar.axes.push(RadarAxis { id, label, span });
                let after = after.trim_start();
                if after.is_empty() {
                    break;
                }
                let Some(next) = after.strip_prefix(',') else {
                    return Err(ParseError::new(span, format!("unexpected `{after}`"))
                        .with_help("separate axes with commas: `axis a, b[\"Label\"]`"));
                };
                rest = next;
            }
        } else if let Some(rest) = keyword(line, "curve") {
            let (id, label, after) = named(rest, span, "curve")?;
            let after = after.trim();
            let Some(body) = after.strip_prefix('{').and_then(|b| b.strip_suffix('}')) else {
                return Err(
                    ParseError::new(span, format!("curve `{id}` needs values in braces"))
                        .with_help("write `curve a{1, 2, 3}` or `curve a{x: 1, y: 2}`"),
                );
            };
            if radar.curves.iter().any(|c| c.id == id) || pending.iter().any(|p| p.0 == id) {
                return Err(ParseError::new(span, format!("duplicate curve `{id}`")));
            }
            pending.push((id, label, body.to_string(), span));
        } else if let Some(rest) = keyword(line, "max") {
            radar.max = Some(number(rest, span)?);
        } else if let Some(rest) = keyword(line, "min") {
            radar.min = number(rest, span)?;
        } else if let Some(rest) = keyword(line, "ticks") {
            let value = number(rest, span)?;
            if !(1.0..=50.0).contains(&value) {
                return Err(ParseError::new(span, "ticks must be between 1 and 50"));
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Range checked.
            {
                radar.ticks = value.round() as usize;
            }
        } else if let Some(rest) = keyword(line, "graticule") {
            radar.graticule = match rest {
                "circle" => Graticule::Circle,
                "polygon" => Graticule::Polygon,
                other => {
                    return Err(
                        ParseError::new(span, format!("unknown graticule `{other}`"))
                            .with_help("use `graticule circle` or `graticule polygon`"),
                    );
                }
            };
        } else if let Some(rest) = keyword(line, "showLegend") {
            radar.show_legend = match rest {
                "" | "true" => true,
                "false" => false,
                other => {
                    return Err(ParseError::new(
                        span,
                        format!("`{other}` is not true or false"),
                    ));
                }
            };
        } else {
            return Err(
                ParseError::new(span, format!("unexpected `{line}`")).with_help(
                    "statements are title, axis, curve, max, min, ticks, graticule and showLegend",
                ),
            );
        }
    }
    for (id, label, body, span) in pending {
        let mut values = vec![0.0; radar.axes.len()];
        let entries: Vec<&str> = body
            .split(',')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .collect();
        let keyed = entries.first().is_some_and(|e| e.contains(':'));
        if keyed {
            for entry in entries {
                let Some((key, value)) = entry.split_once(':') else {
                    return Err(ParseError::new(
                        span,
                        format!("expected `axis: value`, found `{entry}`"),
                    )
                    .with_help("do not mix positional and keyed values in one curve"));
                };
                let key = key.trim();
                let Some(index) = radar.axes.iter().position(|a| a.id == key) else {
                    return Err(ParseError::new(
                        span,
                        format!("curve `{id}` names unknown axis `{key}`"),
                    ));
                };
                values[index] = number(value, span)?;
            }
        } else {
            if entries.len() > radar.axes.len() {
                return Err(ParseError::new(
                    span,
                    format!(
                        "curve `{id}` has {} values but there are {} axes",
                        entries.len(),
                        radar.axes.len()
                    ),
                ));
            }
            for (index, entry) in entries.iter().enumerate() {
                values[index] = number(entry, span)?;
            }
        }
        radar.curves.push(RadarCurve {
            id,
            label,
            values,
            span,
        });
    }
    Ok(radar)
}

/// Number of laid-out elements, for resource limits.
#[must_use]
pub const fn element_count(radar: &Radar) -> usize {
    radar.axes.len() * (radar.curves.len() + 1) + radar.ticks
}

#[cfg(feature = "layout")]
fn series(index: usize) -> u8 {
    u8::try_from(index % 12).unwrap_or(0)
}

#[cfg(feature = "layout")]
/// Lay out a radar chart.
#[must_use]
pub fn layout(radar: &Radar, config: &Config, metrics: &Metrics<'_>) -> Scene {
    if metrics.is_cells() {
        layout_cells(radar, config)
    } else {
        layout_pixels(radar, config, metrics)
    }
}

#[cfg(feature = "layout")]
fn config_number(config: &Config, key: &str) -> Option<f64> {
    config
        .raw
        .get("radar")
        .and_then(|r| r.get(key))
        .and_then(ConfigValue::as_f64)
}

#[cfg(feature = "layout")]
#[allow(clippy::too_many_lines, clippy::cast_precision_loss)] // Rings, spokes, curves, legend.
fn layout_pixels(radar: &Radar, config: &Config, metrics: &Metrics<'_>) -> Scene {
    let theme = Theme::from_config(config);
    let pad = metrics.diagram_pad.max(8.0);
    let width = config_number(config, "width")
        .unwrap_or(600.0)
        .clamp(100.0, 4000.0);
    let height = config_number(config, "height")
        .unwrap_or(600.0)
        .clamp(100.0, 4000.0);
    let margin = config_number(config, "marginTop")
        .unwrap_or(50.0)
        .clamp(0.0, 500.0);
    let scale_factor = config_number(config, "axisScaleFactor")
        .unwrap_or(1.0)
        .clamp(0.1, 2.0);
    let label_factor = config_number(config, "axisLabelFactor")
        .unwrap_or(1.05)
        .clamp(0.5, 2.0);
    let title_h = if radar.title.is_some() { 40.0 } else { 0.0 };
    let radius = ((width.min(height) / 2.0) - margin) * scale_factor;
    let radius = radius.max(20.0);
    let center = Point::new(pad + width / 2.0, pad + title_h + height / 2.0);
    let count = radar.axes.len();
    let angle = |index: usize| index as f64 * 2.0 * PI / count.max(1) as f64;
    let at = |index: usize, r: f64| {
        let a = angle(index);
        Point::new(
            r.mul_add(sine(a), center.x),
            r.mul_add(-cosine(a), center.y),
        )
    };
    let (min, max) = radar.range();
    let mut scene = Scene {
        units: metrics.units,
        ..Scene::default()
    };
    let grid_style = Style::parse("fill:none");
    for tick in 1..=radar.ticks {
        let r = radius * tick as f64 / radar.ticks as f64;
        match radar.graticule {
            Graticule::Circle => scene.items.push(Item::Circle(CircleItem {
                center,
                radius: r,
                role: Role::Grid,
                style: grid_style.clone(),
                label: None,
            })),
            Graticule::Polygon if count >= 3 => scene.items.push(Item::Polygon(PolygonItem {
                points: (0..count).map(|i| at(i, r)).collect(),
                role: Role::Grid,
                style: grid_style.clone(),
            })),
            Graticule::Polygon => {}
        }
        let value = (max - min).mul_add(tick as f64 / radar.ticks as f64, min);
        scene.items.push(Item::Text(TextItem {
            pos: Point::new(center.x + 4.0, center.y - r),
            anchor: Anchor::Start,
            label: Label::plain(&format_number(value)),
            role: Role::MutedText,
            scale: 0.7,
            ..TextItem::default()
        }));
    }
    for (index, axis) in radar.axes.iter().enumerate() {
        scene.items.push(Item::Line(LineItem {
            from: center,
            to: at(index, radius),
            role: Role::Axis,
            ..LineItem::default()
        }));
        let pos = at(index, radius.mul_add(label_factor, 8.0));
        let s = sine(angle(index));
        let anchor = if s > 0.2 {
            Anchor::Start
        } else if s < -0.2 {
            Anchor::End
        } else {
            Anchor::Middle
        };
        scene.items.push(Item::Text(TextItem {
            pos,
            anchor,
            label: Label::plain(&axis.label),
            role: Role::Text,
            scale: 0.9,
            ..TextItem::default()
        }));
    }
    // `themeVariables: { radar: { curveOpacity } }`.
    let opacity = config
        .raw
        .get("themeVariables")
        .and_then(|v| v.get("radar"))
        .and_then(|r| r.get("curveOpacity"))
        .and_then(ConfigValue::as_f64)
        .filter(|v| (0.0..=1.0).contains(v))
        .unwrap_or(0.5);
    for (index, curve) in radar.curves.iter().enumerate() {
        let color = theme.series(series(index)).hex();
        let points: Vec<Point> = curve
            .values
            .iter()
            .enumerate()
            .map(|(i, v)| at(i, radius * ((v - min) / (max - min)).clamp(0.0, 1.0)))
            .collect();
        if points.len() >= 2 {
            scene.items.push(Item::Polygon(PolygonItem {
                points,
                role: Role::Series(series(index)),
                style: Style::parse(&format!(
                    "fill-opacity:{opacity},stroke:{color},stroke-width:2"
                )),
            }));
        }
    }
    let mut right = radius.mul_add(label_factor, center.x) + 8.0;
    // Axis labels extend past the rings; leave room for the longest.
    let label_room = radar
        .axes
        .iter()
        .map(|a| metrics.text_width(&a.label) * 0.9)
        .fold(0.0, f64::max);
    right += label_room;
    let mut scene_w = (pad + width).max(right) + pad;
    if radar.show_legend && !radar.curves.is_empty() {
        let legend_x = (center.x + radius + label_room + 30.0).max(pad + width);
        let mut legend_right = legend_x;
        for (index, curve) in radar.curves.iter().enumerate() {
            let y = (index as f64).mul_add(22.0, pad + title_h + 10.0);
            scene.items.push(Item::Rect(RectItem {
                rect: Rect::new(legend_x, y, 16.0, 16.0),
                role: Role::Series(series(index)),
                ..RectItem::default()
            }));
            scene.items.push(Item::Text(TextItem {
                pos: Point::new(legend_x + 24.0, y + 8.0),
                anchor: Anchor::Start,
                label: Label::plain(&curve.label),
                role: Role::Text,
                scale: 0.9,
                ..TextItem::default()
            }));
            legend_right = legend_right.max(legend_x + 24.0 + metrics.text_width(&curve.label));
        }
        scene_w = scene_w.max(legend_right + pad);
    }
    // Left labels may also extend past the rings.
    let left_extent = radius.mul_add(-label_factor, center.x) - 8.0 - label_room;
    if left_extent < pad {
        scene.translate(pad - left_extent, 0.0);
        scene_w += pad - left_extent;
    }
    scene.width = scene_w;
    scene.height = pad + title_h + height + pad;
    if let Some(title) = &radar.title {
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
    clippy::cast_sign_loss,
    clippy::too_many_lines
)] // Small cell counts; title, legend, then one bar row per curve and axis.
#[cfg(feature = "layout")]
fn layout_cells(radar: &Radar, config: &Config) -> Scene {
    let theme = Theme::from_config(config);
    let (min, max) = radar.range();
    let label_w = radar
        .axes
        .iter()
        .map(|a| str_cells(&a.label))
        .max()
        .unwrap_or(0)
        .min(24);
    let bar_x = (label_w + 2) as f64;
    let bar_max = 32.0;
    let mut scene = Scene {
        units: Units::Cells,
        ..Scene::default()
    };
    let mut y = 0.0;
    let mut width: f64 = bar_x + bar_max + 8.0;
    if let Some(title) = &radar.title {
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
    let swatch =
        |index: usize| Style::parse(&format!("color:{}", theme.series(series(index)).hex()));
    if radar.show_legend && !radar.curves.is_empty() {
        let mut x = bar_x;
        for (index, curve) in radar.curves.iter().enumerate() {
            scene.items.push(Item::Text(TextItem {
                pos: Point::new(x, y + 0.5),
                anchor: Anchor::Start,
                label: Label::plain("■"),
                role: Role::Text,
                style: swatch(index),
                scale: 1.0,
                ..TextItem::default()
            }));
            scene.items.push(text_item(
                x + 2.0,
                y + 0.5,
                Anchor::Start,
                &curve.label,
                Role::Text,
            ));
            x += str_cells(&curve.label) as f64 + 4.0;
        }
        width = width.max(x);
        y += 2.0;
    }
    for (axis_index, axis) in radar.axes.iter().enumerate() {
        scene.items.push(text_item(
            0.0,
            y + 0.5,
            Anchor::Start,
            &super::gantt::truncate(&axis.label, label_w),
            Role::Text,
        ));
        for (index, curve) in radar.curves.iter().enumerate() {
            let value = curve.values.get(axis_index).copied().unwrap_or(0.0);
            let share = ((value - min) / (max - min)).clamp(0.0, 1.0);
            let cells = (share * bar_max).round();
            scene.items.push(Item::Text(TextItem {
                pos: Point::new(bar_x - 1.0, y + 0.5),
                anchor: Anchor::Start,
                label: Label::plain("│"),
                role: Role::Axis,
                scale: 1.0,
                ..TextItem::default()
            }));
            if cells >= 1.0 {
                scene.items.push(Item::Rect(RectItem {
                    rect: Rect::new(bar_x, y, cells, 1.0),
                    role: Role::Series(series(index)),
                    style: Style::parse(&format!("fill:{}", theme.series(series(index)).hex())),
                    ..RectItem::default()
                }));
            }
            scene.items.push(text_item(
                bar_x + cells + 1.0,
                y + 0.5,
                Anchor::Start,
                &format_number(value),
                Role::MutedText,
            ));
            y += 1.0;
        }
        if radar.curves.is_empty() {
            y += 1.0;
        }
        y += 1.0;
    }
    scene.width = width;
    scene.height = (y - 1.0).max(1.0);
    scene
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::preprocess;

    fn radar(source: &str) -> ParseResult<Radar> {
        parse(&preprocess(source).unwrap())
    }

    #[test]
    fn parses_axes_curves_and_options() {
        let r = radar(
            "radar-beta\n  title Grades\n  axis m[\"Math\"], s[\"Science\"], e[\"English\"]\n  axis h[\"History\"]\n  curve a[\"Alice\"]{85, 90, 80, 70}\n  curve b{e: 60, m: 40}\n  max 100\n  min 0\n  ticks 4\n  graticule polygon\n  showLegend false",
        )
        .unwrap();
        assert_eq!(r.title.as_deref(), Some("Grades"));
        assert_eq!(r.axes.len(), 4);
        assert_eq!(r.axes[1].label, "Science");
        assert_eq!(r.curves[0].values, vec![85.0, 90.0, 80.0, 70.0]);
        assert_eq!(r.curves[1].label, "b");
        assert_eq!(r.curves[1].values, vec![40.0, 0.0, 60.0, 0.0]);
        assert_eq!(r.range(), (0.0, 100.0));
        assert_eq!(r.ticks, 4);
        assert_eq!(r.graticule, Graticule::Polygon);
        assert!(!r.show_legend);
    }

    #[test]
    fn rejects_bad_curves() {
        assert!(radar("radar-beta\naxis a, b\ncurve c{1, 2, 3}").is_err());
        assert!(radar("radar-beta\naxis a, b\ncurve c{z: 1}").is_err());
        assert!(radar("radar-beta\naxis a\ncurve c 1").is_err());
        assert!(radar("radar-beta\ngraticule square").is_err());
        assert!(radar("radar-beta\naxis a, a").is_err());
    }

    #[test]
    fn default_max_is_the_largest_value() {
        let r = radar("radar-beta\naxis a, b\ncurve c{3, 7}").unwrap();
        assert_eq!(r.range(), (0.0, 7.0));
    }
}
