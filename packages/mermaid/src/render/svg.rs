//! SVG text output.
//!
//! Every colour is written inline, so the SVG renders identically without CSS (for example
//! in `bmux_svg`). Arrowheads are explicit shapes, not `<marker>`s, and text is `<text>` /
//! `<tspan>` (no `foreignObject`). All text and attribute values are XML-escaped; links are
//! limited to safe schemes.

use std::fmt::Write as _;

use super::theme::Theme;
use crate::config::CurveStyle;
use crate::geometry::{PI, basis_path, cosine, distance, fmt, linear_path, sine, step_path};
use crate::scene::{
    Anchor, ClusterItem, EdgeItem, Item, LineKind, Marker, NodeItem, NodeShape, PlacedLabel, Point,
    Rect, Role, Scene, TextItem,
};
use crate::style::{Rgb, Style};
use crate::text::Label;

/// SVG rendering options.
#[derive(Debug, Clone, PartialEq)]
pub struct SvgOptions {
    /// Paint a background rectangle.
    pub background: bool,
    /// Scale the output down (never up) so the width is at most this many pixels.
    pub max_width: Option<f64>,
    /// Scale the output down (never up) so the height is at most this many pixels.
    pub max_height: Option<f64>,
    /// Prefix for element ids, to keep several diagrams in one document distinct.
    pub id_prefix: String,
}

impl Default for SvgOptions {
    fn default() -> Self {
        Self {
            background: true,
            max_width: None,
            max_height: None,
            id_prefix: "mermaid".into(),
        }
    }
}

/// Escape text for XML content and attribute values.
#[must_use]
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Whether a link target is safe to emit.
#[must_use]
pub fn safe_link(target: &str) -> bool {
    let lower = target.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.chars().any(char::is_control) {
        return false;
    }
    match lower.find(':') {
        Some(colon) => {
            let scheme = &lower[..colon];
            if scheme.contains(['/', '?', '#']) {
                return true;
            }
            matches!(scheme, "http" | "https" | "mailto")
        }
        None => true,
    }
}

struct Writer<'a> {
    out: String,
    theme: &'a Theme,
    line_height: f64,
}

/// Render a pixel-unit scene to SVG.
#[must_use]
#[allow(clippy::too_many_lines)] // One arm per scene item kind.
pub fn render_svg(scene: &Scene, theme: &Theme, options: &SvgOptions) -> String {
    let width = scene.width.max(1.0);
    let height = scene.height.max(1.0);
    let mut scale: f64 = 1.0;
    if let Some(max) = options.max_width.filter(|m| *m > 0.0) {
        scale = scale.min(max / width);
    }
    if let Some(max) = options.max_height.filter(|m| *m > 0.0) {
        scale = scale.min(max / height);
    }
    let mut w = Writer {
        out: String::with_capacity(4096),
        theme,
        line_height: theme.font_size * 1.5,
    };
    let id = escape(&options.id_prefix);
    let _ = write!(
        w.out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" id="{id}" width="{}" height="{}" viewBox="0 0 {} {}" role="graphics-document document" font-family="{}" font-size="{}">"#,
        fmt(width * scale),
        fmt(height * scale),
        fmt(width),
        fmt(height),
        escape(&theme.font_family),
        fmt(theme.font_size),
    );
    if let Some(title) = &scene.title {
        let _ = write!(w.out, "<title>{}</title>", escape(title));
    }
    if let Some(description) = &scene.description {
        let _ = write!(w.out, "<desc>{}</desc>", escape(description));
    }
    if options.background {
        let _ = write!(
            w.out,
            r#"<rect class="background" x="0" y="0" width="{}" height="{}" fill="{}"/>"#,
            fmt(width),
            fmt(height),
            theme.background.hex()
        );
    }
    for item in &scene.items {
        match item {
            Item::Cluster(cluster) => w.cluster(cluster),
            Item::Node(node) => w.node(node),
            Item::Edge(edge) => w.edge(edge),
            Item::Text(text) => w.text_item(text),
            Item::Rect(rect) => {
                let colors = theme.role(rect.role);
                let fill = if rect.outline_only {
                    "none".to_string()
                } else {
                    pick(&rect.style, "fill", colors.fill)
                };
                let stroke = pick(&rect.style, "stroke", Some(colors.stroke));
                let _ = write!(
                    w.out,
                    r#"<rect class="{}" x="{}" y="{}" width="{}" height="{}" rx="{}" fill="{fill}" stroke="{stroke}" stroke-width="{}"{}/>"#,
                    role_class(rect.role),
                    fmt(rect.rect.x),
                    fmt(rect.rect.y),
                    fmt(rect.rect.width.max(0.0)),
                    fmt(rect.rect.height.max(0.0)),
                    fmt(rect.radius),
                    stroke_width(&rect.style, 1.0),
                    dash(rect.line, &rect.style),
                );
            }
            Item::Line(line) => {
                if line.line == LineKind::Invisible {
                    continue;
                }
                let colors = theme.role(line.role);
                let _ = write!(
                    w.out,
                    r#"<line class="{}" x1="{}" y1="{}" x2="{}" y2="{}" stroke="{}" stroke-width="{}"{}/>"#,
                    role_class(line.role),
                    fmt(line.from.x),
                    fmt(line.from.y),
                    fmt(line.to.x),
                    fmt(line.to.y),
                    pick(&line.style, "stroke", Some(colors.stroke)),
                    stroke_width(
                        &line.style,
                        if line.line == LineKind::Thick {
                            3.0
                        } else {
                            1.0
                        }
                    ),
                    dash(line.line, &line.style),
                );
            }
            Item::Polyline(poly) => {
                let colors = theme.role(poly.role);
                let stroke = colors.fill.unwrap_or(colors.stroke);
                let _ = write!(
                    w.out,
                    r#"<path class="{}" d="{}" fill="none" stroke="{}" stroke-width="2"{}/>"#,
                    role_class(poly.role),
                    linear_path(&poly.points),
                    stroke.hex(),
                    dash(poly.line, &Style::default()),
                );
            }
            Item::Polygon(poly) => {
                let colors = theme.role(poly.role);
                let mut d = linear_path(&poly.points);
                d.push('Z');
                let opacity = poly
                    .style
                    .get("fill-opacity")
                    .filter(|v| v.parse::<f64>().is_ok())
                    .map_or_else(String::new, |v| format!(r#" fill-opacity="{v}""#));
                let _ = write!(
                    w.out,
                    r#"<path class="{}" d="{d}" fill="{}"{opacity} stroke="{}" stroke-width="{}"/>"#,
                    role_class(poly.role),
                    pick(&poly.style, "fill", colors.fill),
                    pick(&poly.style, "stroke", Some(colors.stroke)),
                    stroke_width(&poly.style, 1.0),
                );
            }
            Item::Circle(circle) => {
                let colors = theme.role(circle.role);
                let _ = write!(
                    w.out,
                    r#"<circle class="{}" cx="{}" cy="{}" r="{}" fill="{}" stroke="{}" stroke-width="{}"/>"#,
                    role_class(circle.role),
                    fmt(circle.center.x),
                    fmt(circle.center.y),
                    fmt(circle.radius.max(0.0)),
                    pick(&circle.style, "fill", colors.fill),
                    pick(&circle.style, "stroke", Some(colors.stroke)),
                    stroke_width(&circle.style, 1.0),
                );
                if let Some(label) = &circle.label {
                    w.label(
                        label,
                        circle.center,
                        Anchor::Middle,
                        colors.text,
                        1.0,
                        false,
                    );
                }
            }
            Item::Wedge(wedge) => {
                let colors = theme.role(wedge.role);
                let fill = colors.fill.unwrap_or(colors.stroke).hex();
                let sweep = (wedge.end - wedge.start).abs();
                let (cx, cy, r) = (wedge.center.x, wedge.center.y, wedge.radius);
                if sweep >= 2.0f64.mul_add(PI, -1e-9) {
                    let _ = write!(
                        w.out,
                        r#"<circle class="pie-slice" cx="{}" cy="{}" r="{}" fill="{fill}" stroke="{}" stroke-width="2"/>"#,
                        fmt(cx),
                        fmt(cy),
                        fmt(r),
                        theme.background.hex()
                    );
                } else {
                    let at = |angle: f64| {
                        Point::new(r.mul_add(sine(angle), cx), r.mul_add(-cosine(angle), cy))
                    };
                    let a = at(wedge.start);
                    let b = at(wedge.end);
                    let _ = write!(
                        w.out,
                        r#"<path class="pie-slice" d="M{},{}L{},{}A{},{} 0 {} 1 {},{}Z" fill="{fill}" stroke="{}" stroke-width="2"/>"#,
                        fmt(cx),
                        fmt(cy),
                        fmt(a.x),
                        fmt(a.y),
                        fmt(r),
                        fmt(r),
                        u8::from(sweep > PI),
                        fmt(b.x),
                        fmt(b.y),
                        theme.background.hex()
                    );
                }
            }
        }
    }
    w.out.push_str("</svg>");
    w.out
}

fn pick(style: &Style, key: &str, fallback: Option<Rgb>) -> String {
    style.get(key).map_or_else(
        || fallback.map_or_else(|| "none".to_string(), Rgb::hex),
        escape,
    )
}

fn stroke_width(style: &Style, fallback: f64) -> String {
    style
        .get("stroke-width")
        .map(|v| v.trim_end_matches("px").to_string())
        .filter(|v| v.parse::<f64>().is_ok())
        .unwrap_or_else(|| fmt(fallback))
}

fn dash(line: LineKind, style: &Style) -> String {
    if let Some(value) = style.get("stroke-dasharray") {
        return format!(r#" stroke-dasharray="{}""#, escape(value));
    }
    match line {
        LineKind::Dotted => r#" stroke-dasharray="3 3""#.to_string(),
        _ => String::new(),
    }
}

const fn role_class(role: Role) -> &'static str {
    match role {
        Role::Node => "node",
        Role::Cluster => "cluster",
        Role::Edge => "edge",
        Role::EdgeLabel => "edge-label",
        Role::Note => "note",
        Role::Actor => "actor",
        Role::Lifeline => "lifeline",
        Role::Activation => "activation",
        Role::Frame => "frame",
        Role::FrameLabel => "frame-label",
        Role::SequenceNumber => "sequence-number",
        Role::Title => "title",
        Role::Text => "text",
        Role::MutedText => "muted",
        Role::Grid => "grid",
        Role::Axis => "axis",
        Role::Terminal => "terminal",
        Role::Series(_) => "series",
        Role::SeriesBackground(_) => "series-bg",
        Role::Task(_) => "task",
        Role::Highlight => "highlight",
    }
}

impl Writer<'_> {
    fn label(
        &mut self,
        label: &Label,
        center: Point,
        anchor: Anchor,
        color: Rgb,
        scale: f64,
        bold: bool,
    ) {
        let line_height = self.line_height * scale;
        #[allow(clippy::cast_precision_loss)] // Line counts are small.
        let count = label.lines.len().max(1) as f64;
        let top = center.y - count * line_height / 2.0;
        let anchor_attr = match anchor {
            Anchor::Start => "start",
            Anchor::Middle => "middle",
            Anchor::End => "end",
        };
        let size_attr = if (scale - 1.0).abs() > 1e-9 {
            format!(r#" font-size="{}""#, fmt(self.theme.font_size * scale))
        } else {
            String::new()
        };
        let weight = if bold { r#" font-weight="bold""# } else { "" };
        for (index, line) in label.lines.iter().enumerate() {
            if line.iter().all(|run| run.text.is_empty()) {
                continue;
            }
            #[allow(clippy::cast_precision_loss)] // Line counts are small.
            let baseline = (self.theme.font_size * scale)
                .mul_add(0.35, (index as f64 + 0.5).mul_add(line_height, top));
            let _ = write!(
                self.out,
                r#"<text x="{}" y="{}" text-anchor="{anchor_attr}" fill="{}"{size_attr}{weight}>"#,
                fmt(center.x),
                fmt(baseline),
                color.hex()
            );
            for run in line {
                let mut attrs = String::new();
                if run.bold {
                    attrs.push_str(r#" font-weight="bold""#);
                }
                if run.italic {
                    attrs.push_str(r#" font-style="italic""#);
                }
                if run.code {
                    attrs.push_str(r#" font-family="monospace""#);
                }
                if attrs.is_empty() {
                    self.out.push_str(&escape(&run.text));
                } else {
                    let _ = write!(self.out, "<tspan{attrs}>{}</tspan>", escape(&run.text));
                }
            }
            self.out.push_str("</text>");
        }
    }

    fn cluster(&mut self, cluster: &ClusterItem) {
        let colors = self.theme.role(cluster.role);
        let r = cluster.rect;
        let _ = write!(
            self.out,
            r#"<g class="cluster" id="{}"><rect x="{}" y="{}" width="{}" height="{}" rx="2" fill="{}" stroke="{}" stroke-width="{}"{}/>"#,
            escape(&cluster.id),
            fmt(r.x),
            fmt(r.y),
            fmt(r.width),
            fmt(r.height),
            pick(&cluster.style, "fill", colors.fill),
            pick(&cluster.style, "stroke", Some(colors.stroke)),
            stroke_width(&cluster.style, 1.0),
            dash(LineKind::Solid, &cluster.style),
        );
        let color = cluster.style.color().unwrap_or(colors.text);
        let center = Point::new(
            r.x + r.width / 2.0,
            r.y + cluster.title_height.max(self.line_height) / 2.0 + 4.0,
        );
        self.label(&cluster.label, center, Anchor::Middle, color, 1.0, false);
        self.out.push_str("</g>");
    }

    fn node(&mut self, node: &NodeItem) {
        let colors = self.theme.role(node.role);
        let fill = pick(&node.style, "fill", colors.fill);
        let stroke = pick(&node.style, "stroke", Some(colors.stroke));
        let width = stroke_width(&node.style, 1.0);
        let dash = dash(LineKind::Solid, &node.style);
        let link = node.link.as_deref().filter(|l| safe_link(l));
        if let Some(link) = link {
            let _ = write!(self.out, r#"<a href="{}">"#, escape(link));
        }
        let classes: String = node.classes.iter().fold(String::new(), |mut acc, c| {
            acc.push(' ');
            acc.push_str(&escape(c));
            acc
        });
        let _ = write!(
            self.out,
            r#"<g class="node{classes}" id="{}">"#,
            escape(&node.id)
        );
        if let Some(tooltip) = &node.tooltip {
            let _ = write!(self.out, "<title>{}</title>", escape(tooltip));
        }
        let (main, extra, filled_extra) = shape_paths(node.shape, node.rect);
        let main_fill = match node.shape {
            NodeShape::SmallCircle | NodeShape::FilledCircle | NodeShape::ForkBar => stroke.clone(),
            NodeShape::BraceLeft | NodeShape::BraceRight | NodeShape::Braces | NodeShape::Text => {
                "none".to_string()
            }
            _ => fill,
        };
        if !main.is_empty() {
            let _ = write!(
                self.out,
                r#"<path d="{main}" fill="{main_fill}" stroke="{stroke}" stroke-width="{width}"{dash}/>"#
            );
        }
        for d in extra {
            let _ = write!(
                self.out,
                r#"<path d="{d}" fill="none" stroke="{stroke}" stroke-width="{width}"/>"#
            );
        }
        for d in filled_extra {
            let _ = write!(self.out, r#"<path d="{d}" fill="{stroke}" stroke="none"/>"#);
        }
        let color = node.style.color().unwrap_or(colors.text);
        let mut center = node.rect.center();
        match node.shape {
            NodeShape::Cylinder | NodeShape::LinedCylinder => {
                center.y += cylinder_ry(node.rect) / 2.0;
            }
            NodeShape::Triangle => center.y += node.rect.height / 6.0,
            NodeShape::FlippedTriangle => center.y -= node.rect.height / 6.0,
            _ => {}
        }
        let bold = node
            .style
            .get("font-weight")
            .is_some_and(|w| w == "bold" || w.parse::<u32>().is_ok_and(|v| v >= 600));
        self.label(&node.label, center, Anchor::Middle, color, 1.0, bold);
        self.out.push_str("</g>");
        if link.is_some() {
            self.out.push_str("</a>");
        }
    }

    fn edge(&mut self, edge: &EdgeItem) {
        if edge.points.len() < 2 {
            return;
        }
        let colors = self.theme.role(edge.role);
        let line_color = if matches!(edge.role, Role::Series(_)) {
            colors.fill.or(Some(colors.stroke))
        } else {
            Some(colors.stroke)
        };
        let stroke = pick(&edge.style, "stroke", line_color);
        let thick = edge.line == LineKind::Thick;
        let base_width = if thick { 3.5 } else { 1.5 };
        let width = stroke_width(&edge.style, base_width);
        let mut points = edge.points.clone();
        let mut heads = String::new();
        if edge.line != LineKind::Invisible {
            let scale = if thick { 1.3 } else { 1.0 };
            let n = points.len();
            let (end, head) = marker_svg(
                edge.end,
                points[n - 2],
                points[n - 1],
                &stroke,
                self.theme,
                scale,
            );
            points[n - 1] = end;
            heads.push_str(&head);
            let (start, head) =
                marker_svg(edge.start, points[1], points[0], &stroke, self.theme, scale);
            points[0] = start;
            heads.push_str(&head);
            let d = match edge.curve {
                CurveStyle::Basis => basis_path(&points),
                CurveStyle::Linear => linear_path(&points),
                CurveStyle::Step => step_path(&points),
            };
            let _ = write!(
                self.out,
                r#"<g class="edge" id="{}"><path d="{d}" fill="none" stroke="{stroke}" stroke-width="{width}"{}/>{heads}</g>"#,
                escape(&edge.id),
                dash(edge.line, &edge.style),
            );
        }
        for label in [&edge.label, &edge.start_label, &edge.end_label]
            .into_iter()
            .flatten()
        {
            self.edge_label(label, edge.role, &edge.style);
        }
    }

    fn edge_label(&mut self, placed: &PlacedLabel, role: Role, style: &Style) {
        if placed.label.is_empty() {
            return;
        }
        let colors = self.theme.role(Role::EdgeLabel);
        let rect = placed.rect();
        let background = if role == Role::Edge {
            colors.fill.map_or_else(|| "none".into(), Rgb::hex)
        } else {
            self.theme.background.hex()
        };
        let _ = write!(
            self.out,
            r#"<g class="edge-label"><rect x="{}" y="{}" width="{}" height="{}" fill="{background}" opacity="0.85"/>"#,
            fmt(rect.x),
            fmt(rect.y),
            fmt(rect.width),
            fmt(rect.height)
        );
        let color = style.color().unwrap_or(colors.text);
        self.label(
            &placed.label,
            placed.center,
            Anchor::Middle,
            color,
            1.0,
            false,
        );
        self.out.push_str("</g>");
    }

    fn text_item(&mut self, text: &TextItem) {
        let colors = self.theme.role(text.role);
        let color = text.style.color().unwrap_or(colors.text);
        let scale = if text.scale > 0.0 { text.scale } else { 1.0 };
        let rotated = text.rotate.is_finite() && text.rotate.abs() > 1e-9;
        if rotated {
            let _ = write!(
                self.out,
                r#"<g transform="rotate({} {} {})">"#,
                fmt(text.rotate),
                fmt(text.pos.x),
                fmt(text.pos.y)
            );
        }
        self.label(
            &text.label,
            text.pos,
            text.anchor,
            color,
            scale,
            text.bold || text.role == Role::Title,
        );
        if rotated {
            self.out.push_str("</g>");
        }
    }
}

/// Draw an end marker pointing from `from` to `tip`. Returns the shortened line end and the
/// marker markup.
#[allow(clippy::too_many_lines)] // One arm per marker.
fn marker_svg(
    marker: Marker,
    from: Point,
    tip: Point,
    stroke: &str,
    theme: &Theme,
    scale: f64,
) -> (Point, String) {
    let len = distance(from, tip);
    if marker == Marker::None || len < 1e-6 {
        return (tip, String::new());
    }
    let d = Point::new((tip.x - from.x) / len, (tip.y - from.y) / len);
    let n = Point::new(-d.y, d.x);
    let at = |along: f64, across: f64| {
        Point::new(
            n.x.mul_add(across, d.x.mul_add(-along, tip.x)),
            n.y.mul_add(across, d.y.mul_add(-along, tip.y)),
        )
    };
    let poly = |points: &[Point], fill: &str| {
        let mut path = linear_path(points);
        path.push('Z');
        format!(r#"<path d="{path}" fill="{fill}" stroke="{stroke}" stroke-width="1"/>"#)
    };
    let lines = |segments: &[(Point, Point)]| {
        let mut d = String::new();
        for (a, b) in segments {
            let _ = write!(d, "M{},{}L{},{}", fmt(a.x), fmt(a.y), fmt(b.x), fmt(b.y));
        }
        format!(r#"<path d="{d}" fill="none" stroke="{stroke}" stroke-width="1.5"/>"#)
    };
    let circle = |center: Point, r: f64, fill: &str| {
        format!(
            r#"<circle cx="{}" cy="{}" r="{}" fill="{fill}" stroke="{stroke}" stroke-width="1.5"/>"#,
            fmt(center.x),
            fmt(center.y),
            fmt(r)
        )
    };
    let bg = theme.background.hex();
    let s = scale;
    match marker {
        Marker::None => (tip, String::new()),
        Marker::Arrow => (
            at(9.0 * s, 0.0),
            poly(
                &[tip, at(10.0 * s, 4.5 * s), at(10.0 * s, -4.5 * s)],
                stroke,
            ),
        ),
        Marker::OpenArrow => (
            tip,
            lines(&[(at(10.0 * s, 5.0 * s), tip), (tip, at(10.0 * s, -5.0 * s))]),
        ),
        Marker::HalfArrowTop => (tip, lines(&[(at(10.0 * s, 5.0 * s), tip)])),
        Marker::HalfArrowBottom => (tip, lines(&[(at(10.0 * s, -5.0 * s), tip)])),
        Marker::Circle => (at(9.0 * s, 0.0), circle(at(4.5 * s, 0.0), 4.0 * s, stroke)),
        Marker::Cross => (
            at(6.0 * s, 0.0),
            lines(&[
                (at(1.0 * s, 4.0 * s), at(9.0 * s, -4.0 * s)),
                (at(1.0 * s, -4.0 * s), at(9.0 * s, 4.0 * s)),
            ]),
        ),
        Marker::Triangle => (
            at(16.0, 0.0),
            poly(&[tip, at(16.0, 8.0), at(16.0, -8.0)], &bg),
        ),
        Marker::Diamond => (
            at(18.0, 0.0),
            poly(&[tip, at(9.0, 6.0), at(18.0, 0.0), at(9.0, -6.0)], stroke),
        ),
        Marker::DiamondOpen => (
            at(18.0, 0.0),
            poly(&[tip, at(9.0, 6.0), at(18.0, 0.0), at(9.0, -6.0)], &bg),
        ),
        Marker::Lollipop => (at(12.0, 0.0), circle(at(6.0, 0.0), 6.0, &bg)),
        Marker::ExactlyOne => (
            tip,
            lines(&[
                (at(8.0, 7.0), at(8.0, -7.0)),
                (at(14.0, 7.0), at(14.0, -7.0)),
            ]),
        ),
        Marker::ZeroOrOne => (
            at(24.0, 0.0),
            format!(
                "{}{}{}",
                lines(&[(at(8.0, 7.0), at(8.0, -7.0)), (tip, at(14.0, 0.0))]),
                circle(at(19.0, 0.0), 5.0, &bg),
                ""
            ),
        ),
        Marker::OneOrMore => (
            tip,
            lines(&[
                (at(14.0, 0.0), at(0.0, 8.0)),
                (at(14.0, 0.0), at(0.0, -8.0)),
                (at(18.0, 7.0), at(18.0, -7.0)),
            ]),
        ),
        Marker::ZeroOrMore => (
            at(28.0, 0.0),
            format!(
                "{}{}",
                lines(&[
                    (at(14.0, 0.0), at(0.0, 8.0)),
                    (at(14.0, 0.0), at(0.0, -8.0)),
                    (tip, at(18.0, 0.0))
                ]),
                circle(at(23.0, 0.0), 5.0, &bg)
            ),
        ),
    }
}

fn cylinder_ry(r: Rect) -> f64 {
    (r.height * 0.1).min(r.width / 6.0).max(1.0)
}

/// SVG path data for a node outline: (outline, extra stroked lines, extra filled shapes).
#[must_use]
#[allow(
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::match_same_arms
)] // One arm per shape, in x, y, w, h geometry.
pub fn shape_paths(shape: NodeShape, r: Rect) -> (String, Vec<String>, Vec<String>) {
    let (x, y, w, h) = (r.x, r.y, r.width, r.height);
    let (right, bottom) = (r.right(), r.bottom());
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    let f = fmt;
    let poly = |points: &[(f64, f64)]| {
        let mut d = String::new();
        for (i, (px, py)) in points.iter().enumerate() {
            let _ = write!(d, "{}{},{}", if i == 0 { 'M' } else { 'L' }, f(*px), f(*py));
        }
        d.push('Z');
        d
    };
    let rounded = |radius: f64| {
        let rad = radius.min(h / 2.0).min(w / 2.0);
        format!(
            "M{},{}H{}A{},{} 0 0 1 {},{}V{}A{},{} 0 0 1 {},{}H{}A{},{} 0 0 1 {},{}V{}A{},{} 0 0 1 {},{}Z",
            f(x + rad),
            f(y),
            f(right - rad),
            f(rad),
            f(rad),
            f(right),
            f(y + rad),
            f(bottom - rad),
            f(rad),
            f(rad),
            f(right - rad),
            f(bottom),
            f(x + rad),
            f(rad),
            f(rad),
            f(x),
            f(bottom - rad),
            f(y + rad),
            f(rad),
            f(rad),
            f(x + rad),
            f(y)
        )
    };
    let ellipse = |ecx: f64, ecy: f64, rx: f64, ry: f64| {
        format!(
            "M{},{}A{},{} 0 1 1 {},{}A{},{} 0 1 1 {},{}Z",
            f(ecx - rx),
            f(ecy),
            f(rx),
            f(ry),
            f(ecx + rx),
            f(ecy),
            f(rx),
            f(ry),
            f(ecx - rx),
            f(ecy)
        )
    };
    let rect = poly(&[(x, y), (right, y), (right, bottom), (x, bottom)]);
    let wave = (h / 8.0).min(10.0);
    let document = |x: f64, y: f64, w: f64, h: f64| {
        let (right, bottom) = (x + w, y + h);
        format!(
            "M{},{}H{}V{}C{},{} {},{} {},{}Z",
            f(x),
            f(y),
            f(right),
            f(bottom - wave),
            f(right - w / 4.0),
            f(bottom + wave),
            f(x + w / 4.0),
            f(3.0f64.mul_add(-wave, bottom)),
            f(x),
            f(bottom - wave)
        )
    };
    let line =
        |x1: f64, y1: f64, x2: f64, y2: f64| format!("M{},{}L{},{}", f(x1), f(y1), f(x2), f(y2));
    let inset = (w / 10.0).clamp(4.0, 8.0);
    match shape {
        NodeShape::Rect => (rect, vec![], vec![]),
        NodeShape::RoundRect => (rounded(5.0), vec![], vec![]),
        NodeShape::Stadium => (rounded(h / 2.0), vec![], vec![]),
        NodeShape::Subroutine => (
            rect,
            vec![
                line(x + inset, y, x + inset, bottom),
                line(right - inset, y, right - inset, bottom),
            ],
            vec![],
        ),
        NodeShape::Cylinder | NodeShape::LinedCylinder => {
            let ry = cylinder_ry(r);
            let rx = w / 2.0;
            let main = format!(
                "M{},{}A{},{} 0 0 1 {},{}V{}A{},{} 0 0 1 {},{}Z",
                f(x),
                f(y + ry),
                f(rx),
                f(ry),
                f(right),
                f(y + ry),
                f(bottom - ry),
                f(rx),
                f(ry),
                f(x),
                f(bottom - ry)
            );
            let mut extra = vec![format!(
                "M{},{}A{},{} 0 0 0 {},{}",
                f(x),
                f(y + ry),
                f(rx),
                f(ry),
                f(right),
                f(y + ry)
            )];
            if shape == NodeShape::LinedCylinder {
                extra.push(format!(
                    "M{},{}A{},{} 0 0 0 {},{}",
                    f(x),
                    f(3.0f64.mul_add(ry, y)),
                    f(rx),
                    f(ry),
                    f(right),
                    f(3.0f64.mul_add(ry, y))
                ));
            }
            (main, extra, vec![])
        }
        NodeShape::HorizontalCylinder => {
            let rx = (w * 0.1).min(h / 6.0).max(1.0);
            let ry = h / 2.0;
            let main = format!(
                "M{},{}H{}A{},{} 0 0 1 {},{}H{}A{},{} 0 0 1 {},{}Z",
                f(x + rx),
                f(y),
                f(right - rx),
                f(rx),
                f(ry),
                f(right - rx),
                f(bottom),
                f(x + rx),
                f(rx),
                f(ry),
                f(x + rx),
                f(y)
            );
            (
                main,
                vec![format!(
                    "M{},{}A{},{} 0 0 0 {},{}",
                    f(right - rx),
                    f(y),
                    f(rx),
                    f(ry),
                    f(right - rx),
                    f(bottom)
                )],
                vec![],
            )
        }
        NodeShape::Circle => (ellipse(cx, cy, w / 2.0, h / 2.0), vec![], vec![]),
        NodeShape::DoubleCircle => (
            ellipse(cx, cy, w / 2.0, h / 2.0),
            vec![ellipse(
                cx,
                cy,
                (w / 2.0 - 4.0).max(1.0),
                (h / 2.0 - 4.0).max(1.0),
            )],
            vec![],
        ),
        NodeShape::SmallCircle | NodeShape::FilledCircle => {
            (ellipse(cx, cy, w / 2.0, h / 2.0), vec![], vec![])
        }
        NodeShape::FramedCircle => (
            ellipse(cx, cy, w / 2.0, h / 2.0),
            vec![],
            vec![ellipse(
                cx,
                cy,
                (w / 2.0 - 4.0).max(1.0),
                (h / 2.0 - 4.0).max(1.0),
            )],
        ),
        NodeShape::CrossCircle => {
            let k = std::f64::consts::FRAC_1_SQRT_2 * w / 2.0;
            let j = std::f64::consts::FRAC_1_SQRT_2 * h / 2.0;
            (
                ellipse(cx, cy, w / 2.0, h / 2.0),
                vec![
                    line(cx - k, cy - j, cx + k, cy + j),
                    line(cx - k, cy + j, cx + k, cy - j),
                ],
                vec![],
            )
        }
        NodeShape::Diamond => (
            poly(&[(cx, y), (right, cy), (cx, bottom), (x, cy)]),
            vec![],
            vec![],
        ),
        NodeShape::Hexagon => {
            let m = (h / 4.0).min(w / 4.0);
            (
                poly(&[
                    (x + m, y),
                    (right - m, y),
                    (right, cy),
                    (right - m, bottom),
                    (x + m, bottom),
                    (x, cy),
                ]),
                vec![],
                vec![],
            )
        }
        NodeShape::LeanRight => {
            let s = (h / 2.0).min(w / 4.0);
            (
                poly(&[(x + s, y), (right, y), (right - s, bottom), (x, bottom)]),
                vec![],
                vec![],
            )
        }
        NodeShape::LeanLeft => {
            let s = (h / 2.0).min(w / 4.0);
            (
                poly(&[(x, y), (right - s, y), (right, bottom), (x + s, bottom)]),
                vec![],
                vec![],
            )
        }
        NodeShape::Trapezoid => {
            let s = (h / 2.0).min(w / 4.0);
            (
                poly(&[(x + s, y), (right - s, y), (right, bottom), (x, bottom)]),
                vec![],
                vec![],
            )
        }
        NodeShape::TrapezoidTop => {
            let s = (h / 2.0).min(w / 4.0);
            (
                poly(&[(x, y), (right, y), (right - s, bottom), (x + s, bottom)]),
                vec![],
                vec![],
            )
        }
        NodeShape::Asymmetric => {
            let s = h / 3.0;
            (
                poly(&[
                    (x, y),
                    (right, y),
                    (right, bottom),
                    (x, bottom),
                    (x + s, cy),
                ]),
                vec![],
                vec![],
            )
        }
        NodeShape::Document => (document(x, y, w, h), vec![], vec![]),
        NodeShape::LinedDocument => (
            document(x, y, w, h),
            vec![line(x + inset, y, x + inset, bottom - wave)],
            vec![],
        ),
        NodeShape::MultiDocument => {
            let o = 4.0;
            (
                document(
                    x,
                    2.0f64.mul_add(o, y),
                    2.0f64.mul_add(-o, w),
                    2.0f64.mul_add(-o, h),
                ),
                vec![
                    format!(
                        "M{},{}V{}H{}V{}",
                        f(x + o),
                        f(2.0f64.mul_add(o, y)),
                        f(y + o),
                        f(right - o),
                        f(bottom - wave - o)
                    ),
                    format!(
                        "M{},{}V{}H{}V{}",
                        f(2.0f64.mul_add(o, x)),
                        f(y + o),
                        f(y),
                        f(right),
                        f(2.0f64.mul_add(-o, bottom - wave))
                    ),
                ],
                vec![],
            )
        }
        NodeShape::TaggedDocument => {
            let t = (w / 6.0).min(h / 3.0);
            (
                document(x, y, w, h),
                vec![],
                vec![poly(&[
                    (right, bottom - wave - t),
                    (right, bottom - wave),
                    (right - t, bottom - wave),
                ])],
            )
        }
        NodeShape::Card => {
            let n = (h / 4.0).min(12.0);
            (
                poly(&[
                    (x + n, y),
                    (right, y),
                    (right, bottom),
                    (x, bottom),
                    (x, y + n),
                ]),
                vec![],
                vec![],
            )
        }
        NodeShape::LinedRect => (rect, vec![line(x + inset, y, x + inset, bottom)], vec![]),
        NodeShape::DividedRect => (
            rect,
            vec![line(x, h.mul_add(0.2, y), right, h.mul_add(0.2, y))],
            vec![],
        ),
        NodeShape::StackedRect => {
            let o = 4.0;
            (
                poly(&[
                    (x, y + o),
                    (right - o, y + o),
                    (right - o, bottom),
                    (x, bottom),
                ]),
                vec![format!(
                    "M{},{}V{}H{}V{}H{}",
                    f(x + o),
                    f(y + o),
                    f(y),
                    f(right),
                    f(bottom - o),
                    f(right - o)
                )],
                vec![],
            )
        }
        NodeShape::TaggedRect => {
            let t = (w / 6.0).min(h / 3.0);
            (
                rect,
                vec![],
                vec![poly(&[
                    (right, bottom - t),
                    (right, bottom),
                    (right - t, bottom),
                ])],
            )
        }
        NodeShape::WindowPane => (
            rect,
            vec![
                line(x + inset, y, x + inset, bottom),
                line(x, y + inset, right, y + inset),
            ],
            vec![],
        ),
        NodeShape::SlopedRect => (
            poly(&[
                (x, h.mul_add(0.25, y)),
                (right, y),
                (right, bottom),
                (x, bottom),
            ]),
            vec![],
            vec![],
        ),
        NodeShape::BowTieRect => {
            let c = (h / 4.0).min(w / 6.0);
            (
                format!(
                    "M{},{}H{}A{},{} 0 0 0 {},{}H{}A{},{} 0 0 1 {},{}Z",
                    f(x + c),
                    f(y),
                    f(right),
                    f(c),
                    f(h / 2.0),
                    f(right),
                    f(bottom),
                    f(x + c),
                    f(c),
                    f(h / 2.0),
                    f(x + c),
                    f(y)
                ),
                vec![],
                vec![],
            )
        }
        NodeShape::Display => {
            let c = (h / 4.0).min(w / 6.0);
            (
                format!(
                    "M{},{}H{}A{},{} 0 0 1 {},{}H{}L{},{}Z",
                    f(x + c),
                    f(y),
                    f(right - c),
                    f(c),
                    f(h / 2.0),
                    f(right - c),
                    f(bottom),
                    f(x + c),
                    f(x),
                    f(cy)
                ),
                vec![],
                vec![],
            )
        }
        NodeShape::Delay => {
            let c = (h / 2.0).min(w / 2.0);
            (
                format!(
                    "M{},{}H{}A{},{} 0 0 1 {},{}H{}Z",
                    f(x),
                    f(y),
                    f(right - c),
                    f(c),
                    f(h / 2.0),
                    f(right - c),
                    f(bottom),
                    f(x)
                ),
                vec![],
                vec![],
            )
        }
        NodeShape::Flag => (
            format!(
                "M{},{}C{},{} {},{} {},{}V{}C{},{} {},{} {},{}Z",
                f(x),
                f(y + wave),
                f(x + w / 4.0),
                f(y - wave),
                f(x + 3.0 * w / 4.0),
                f(3.0f64.mul_add(wave, y)),
                f(right),
                f(y + wave),
                f(bottom - wave),
                f(right - w / 4.0),
                f(bottom + wave),
                f(x + w / 4.0),
                f(3.0f64.mul_add(-wave, bottom)),
                f(x),
                f(bottom - wave)
            ),
            vec![],
            vec![],
        ),
        NodeShape::LoopLimit => {
            let n = (h / 4.0).min(w / 6.0);
            (
                poly(&[
                    (x + n, y),
                    (right - n, y),
                    (right, y + n),
                    (right, bottom),
                    (x, bottom),
                    (x, y + n),
                ]),
                vec![],
                vec![],
            )
        }
        NodeShape::Triangle => (
            poly(&[(cx, y), (right, bottom), (x, bottom)]),
            vec![],
            vec![],
        ),
        NodeShape::FlippedTriangle => (poly(&[(x, y), (right, y), (cx, bottom)]), vec![], vec![]),
        NodeShape::Hourglass => (
            poly(&[(x, y), (right, y), (x, bottom), (right, bottom)]),
            vec![],
            vec![],
        ),
        NodeShape::Bolt => (
            poly(&[
                (w.mul_add(0.15, x), y),
                (right, h.mul_add(-0.05, cy)),
                (w.mul_add(0.55, x), h.mul_add(0.1, cy)),
                (w.mul_add(-0.05, right), bottom),
                (x, h.mul_add(0.05, cy)),
                (w.mul_add(0.45, x), h.mul_add(-0.1, cy)),
            ]),
            vec![],
            vec![],
        ),
        NodeShape::Cloud => {
            let mut d = String::new();
            let bumps = 8;
            for i in 0..=bumps {
                let angle = f64::from(i) * 2.0 * PI / f64::from(bumps);
                let px = (w / 2.0 * 0.85).mul_add(cosine(angle), cx);
                let py = (h / 2.0 * 0.85).mul_add(sine(angle), cy);
                if i == 0 {
                    let _ = write!(d, "M{},{}", f(px), f(py));
                } else {
                    let _ = write!(
                        d,
                        "A{},{} 0 0 1 {},{}",
                        f(w / 6.0),
                        f(h / 4.0),
                        f(px),
                        f(py)
                    );
                }
            }
            d.push('Z');
            (d, vec![], vec![])
        }
        NodeShape::Bang => {
            let points: Vec<(f64, f64)> = (0..24)
                .map(|i| {
                    let angle = f64::from(i) * PI / 12.0;
                    let k = if i % 2 == 0 { 1.0 } else { 0.78 };
                    (
                        (w / 2.0 * k).mul_add(cosine(angle), cx),
                        (h / 2.0 * k).mul_add(sine(angle), cy),
                    )
                })
                .collect();
            (poly(&points), vec![], vec![])
        }
        NodeShape::BraceLeft | NodeShape::BraceRight | NodeShape::Braces => {
            let brace = |bx: f64, dir: f64| {
                let k = 6.0 * dir;
                format!(
                    "M{},{}Q{},{} {},{}V{}Q{},{} {},{}Q{},{} {},{}V{}Q{},{} {},{}",
                    f(bx + k),
                    f(y),
                    f(bx),
                    f(y),
                    f(bx),
                    f(y + 6.0),
                    f(cy - 6.0),
                    f(bx),
                    f(cy),
                    f(bx - k),
                    f(cy),
                    f(bx),
                    f(cy),
                    f(bx),
                    f(cy + 6.0),
                    f(bottom - 6.0),
                    f(bx),
                    f(bottom),
                    f(bx + k),
                    f(bottom)
                )
            };
            let mut extra = Vec::new();
            if matches!(shape, NodeShape::BraceLeft | NodeShape::Braces) {
                extra.push(brace(x + 6.0, 1.0));
            }
            if matches!(shape, NodeShape::BraceRight | NodeShape::Braces) {
                extra.push(brace(right - 6.0, -1.0));
            }
            (String::new(), extra, vec![])
        }
        NodeShape::ForkBar => (rect, vec![], vec![]),
        NodeShape::Text => (String::new(), vec![], vec![]),
        NodeShape::Note => {
            let fold = (w.min(h) / 4.0).min(10.0);
            (
                poly(&[
                    (x, y),
                    (right - fold, y),
                    (right, y + fold),
                    (right, bottom),
                    (x, bottom),
                ]),
                vec![format!(
                    "M{},{}V{}H{}",
                    f(right - fold),
                    f(y),
                    f(y + fold),
                    f(right)
                )],
                vec![],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_and_links() {
        assert_eq!(
            escape("<a href=\"x\">&'"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
        );
        assert!(safe_link("https://example.com"));
        assert!(safe_link("/docs/page#x"));
        assert!(!safe_link("javascript:alert(1)"));
        assert!(!safe_link(" JavaScript:alert(1)"));
        assert!(!safe_link("data:text/html,x"));
    }
}
