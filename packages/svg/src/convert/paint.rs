//! Paint servers: linear and radial gradients and patterns, with `href` inheritance.

use std::sync::Arc;

use bmux_raster::path::Transform;

use crate::doc::NodeId;
use crate::tree::{
    BaseGradient, Group, LinearGradient, Paint, Pattern, RadialGradient, Rect, SpreadMethod, Stop,
    Units,
};
use crate::values::{
    Color, ColorValue, Length, Unit, parse_aspect, parse_color, parse_length, parse_transform,
    parse_view_box,
};

use super::{Axis, Converter, PaintServer, State, parse_opacity};

/// Longest `href` chain followed.
const MAX_HREF_CHAIN: usize = 32;

impl Converter<'_> {
    /// The chain `node`, its `href` target, and so on (cycle-safe).
    pub fn href_chain(&self, node: NodeId) -> Vec<NodeId> {
        let mut chain = vec![node];
        let mut current = node;
        while let Some(next) = self.doc.href(current) {
            if chain.contains(&next) || chain.len() >= MAX_HREF_CHAIN {
                break;
            }
            chain.push(next);
            current = next;
        }
        chain
    }

    /// The first valid value of attribute `name` along the chain (invalid values are
    /// skipped, as resvg and browsers do for inherited gradient and pattern attributes).
    fn chain_parse<T>(
        &self,
        chain: &[NodeId],
        name: &str,
        tags: &[&str],
        parse: impl Fn(&str) -> Option<T>,
    ) -> Option<(NodeId, T)> {
        chain.iter().find_map(|&n| {
            if !tags.iter().any(|t| self.doc.is(n, t)) {
                return None;
            }
            self.doc.attr(n, name).and_then(&parse).map(|v| (n, v))
        })
    }

    /// The first element of the chain with attribute `name`, filtered to tags in `tags`.
    fn chain_attr<'b>(
        &'b self,
        chain: &[NodeId],
        name: &str,
        tags: &[&str],
    ) -> Option<(NodeId, &'b str)> {
        chain.iter().find_map(|&n| {
            if !tags.iter().any(|t| self.doc.is(n, t)) {
                return None;
            }
            self.doc.attr(n, name).map(|v| (n, v))
        })
    }

    pub fn paint_server(&mut self, node: NodeId, state: &State) -> Option<PaintServer> {
        if let Some(cached) = self.paints.get(&node) {
            return Some(cached.clone().map_or(PaintServer::None, PaintServer::Paint));
        }
        let result = match self.doc.tag(node)? {
            "linearGradient" | "radialGradient" => self.convert_gradient(node, state),
            "pattern" => {
                if self.active.contains(&node) {
                    return Some(PaintServer::None);
                }
                self.active.insert(node);
                let p = self.convert_pattern(node, state);
                self.active.remove(&node);
                p
            }
            _ => return None,
        };
        let paint = match result {
            PaintServer::Paint(p) => Some(p),
            PaintServer::None => None,
        };
        self.paints.insert(node, paint.clone());
        Some(paint.map_or(PaintServer::None, PaintServer::Paint))
    }

    fn units(&self, chain: &[NodeId], name: &str, tags: &[&str], default: Units) -> Units {
        match self.chain_attr(chain, name, tags).map(|(_, v)| v.trim()) {
            Some("userSpaceOnUse") => Units::UserSpaceOnUse,
            Some("objectBoundingBox") => Units::ObjectBoundingBox,
            _ => default,
        }
    }

    fn gradient_stops(&self, chain: &[NodeId]) -> Vec<Stop> {
        let source = chain.iter().copied().find(|&n| {
            (self.doc.is(n, "linearGradient") || self.doc.is(n, "radialGradient"))
                && self.doc.element_children(n).any(|c| self.doc.is(c, "stop"))
        });
        let Some(source) = source else {
            return Vec::new();
        };
        let mut stops: Vec<Stop> = Vec::new();
        let children: Vec<NodeId> = self.doc.element_children(source).collect();
        for c in children {
            if !self.doc.is(c, "stop") {
                continue;
            }
            let offset = self
                .doc
                .attr(c, "offset")
                .and_then(|v| {
                    let l = parse_length(v)?;
                    match l.unit {
                        Unit::None => Some(l.n),
                        Unit::Percent => Some(l.n / 100.0),
                        _ => None,
                    }
                })
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            let offset = stops.last().map_or(offset, |s| offset.max(s.offset));
            let color = match self.doc.prop(c, "stop-color").map(parse_color) {
                Some(Some(ColorValue::Color(c))) => c,
                Some(Some(ColorValue::CurrentColor)) => self.current_color(c),
                _ => Color::BLACK,
            };
            let opacity = self
                .doc
                .prop(c, "stop-opacity")
                .and_then(parse_opacity)
                .unwrap_or(1.0);
            stops.push(Stop {
                offset,
                color: Color {
                    a: color.a * opacity,
                    ..color
                },
            });
        }
        stops
    }

    fn gradient_coord(
        &mut self,
        chain: &[NodeId],
        name: &str,
        units: Units,
        axis: Axis,
        state: &State,
        default: Length,
    ) -> f32 {
        let tag = self.doc.tag(chain[0]).unwrap_or("").to_owned();
        let found = self.chain_parse(chain, name, &[tag.as_str()], parse_length);
        let (n, l) = found.unwrap_or((chain[0], default));
        self.user_length(n, l, axis, state, units)
    }

    fn convert_gradient(&mut self, node: NodeId, state: &State) -> PaintServer {
        let chain = self.href_chain(node);
        let grads = ["linearGradient", "radialGradient"];
        let stops = self.gradient_stops(&chain);
        if stops.is_empty() {
            return PaintServer::None;
        }
        if stops.len() == 1 {
            return PaintServer::Paint(Paint::Color(stops[0].color));
        }
        let units = self.units(&chain, "gradientUnits", &grads, Units::ObjectBoundingBox);
        let spread = match self
            .chain_attr(&chain, "spreadMethod", &grads)
            .map(|(_, v)| v.trim())
        {
            Some("reflect") => SpreadMethod::Reflect,
            Some("repeat") => SpreadMethod::Repeat,
            _ => SpreadMethod::Pad,
        };
        let transform = self
            .chain_parse(&chain, "gradientTransform", &grads, parse_attr_transform)
            .map_or(Transform::IDENTITY, |(_, v)| v);
        let reference = if units == Units::ObjectBoundingBox {
            Rect::new(0.0, 0.0, 1.0, 1.0)
        } else {
            Rect::new(0.0, 0.0, state.view_box.w, state.view_box.h)
        };
        let transform = self.apply_origin(node, transform, reference, state, units);
        if transform.invert().is_none() {
            // A degenerate transform paints with the last stop.
            return PaintServer::Paint(Paint::Color(stops[stops.len() - 1].color));
        }
        let color_space = if self.doc.prop(node, "color-interpolation") == Some("linearRGB") {
            crate::tree::ColorSpace::LinearRgb
        } else {
            crate::tree::ColorSpace::Srgb
        };
        let base = BaseGradient {
            color_space,
            id: self.doc.attr(node, "id").unwrap_or("").to_owned(),
            units,
            transform,
            spread,
            stops,
        };
        let pct = |v: f32| Length::new(v, Unit::Percent);
        if self.doc.is(node, "linearGradient") {
            let x1 = self.gradient_coord(&chain, "x1", units, Axis::X, state, pct(0.0));
            let y1 = self.gradient_coord(&chain, "y1", units, Axis::Y, state, pct(0.0));
            let x2 = self.gradient_coord(&chain, "x2", units, Axis::X, state, pct(100.0));
            let y2 = self.gradient_coord(&chain, "y2", units, Axis::Y, state, pct(0.0));
            PaintServer::Paint(Paint::LinearGradient(Arc::new(LinearGradient {
                base,
                x1,
                y1,
                x2,
                y2,
            })))
        } else {
            let cx = self.gradient_coord(&chain, "cx", units, Axis::X, state, pct(50.0));
            let cy = self.gradient_coord(&chain, "cy", units, Axis::Y, state, pct(50.0));
            let r = self.gradient_coord(&chain, "r", units, Axis::Diagonal, state, pct(50.0));
            let has =
                |c: &Self, name: &str| c.chain_attr(&chain, name, &["radialGradient"]).is_some();
            let fx = if has(self, "fx") {
                self.gradient_coord(&chain, "fx", units, Axis::X, state, pct(50.0))
            } else {
                cx
            };
            let fy = if has(self, "fy") {
                self.gradient_coord(&chain, "fy", units, Axis::Y, state, pct(50.0))
            } else {
                cy
            };
            let fr = self.gradient_coord(&chain, "fr", units, Axis::Diagonal, state, pct(0.0));
            if r.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
                return PaintServer::Paint(Paint::Color(base.stops[base.stops.len() - 1].color));
            }
            PaintServer::Paint(Paint::RadialGradient(Arc::new(RadialGradient {
                base,
                cx,
                cy,
                r,
                fx,
                fy,
                fr: fr.max(0.0),
            })))
        }
    }

    fn convert_pattern(&mut self, node: NodeId, state: &State) -> PaintServer {
        let chain = self.href_chain(node);
        let tags = ["pattern"];
        let units = self.units(&chain, "patternUnits", &tags, Units::ObjectBoundingBox);
        let content_units = self.units(&chain, "patternContentUnits", &tags, Units::UserSpaceOnUse);
        let transform = self
            .chain_parse(&chain, "patternTransform", &tags, parse_attr_transform)
            .map_or(Transform::IDENTITY, |(_, v)| v);
        // These transforms act in the referencing element's user space: the origin is
        // relative to the viewport (transform-box: view-box).
        let reference = Rect::new(0.0, 0.0, state.view_box.w, state.view_box.h);
        let transform = self.apply_origin(node, transform, reference, state, Units::UserSpaceOnUse);
        let coord = |c: &mut Self, name: &str, axis: Axis| -> f32 {
            let found = c.chain_parse(&chain, name, &tags, parse_length);
            found.map_or(0.0, |(n, l)| c.user_length(n, l, axis, state, units))
        };
        let x = coord(self, "x", Axis::X);
        let y = coord(self, "y", Axis::Y);
        let w = coord(self, "width", Axis::X);
        let h = coord(self, "height", Axis::Y);
        if !(w > 0.0 && h > 0.0) || transform.invert().is_none() {
            return PaintServer::None;
        }
        let view_box = self
            .chain_attr(&chain, "viewBox", &tags)
            .and_then(|(_, v)| parse_view_box(v))
            .map(|vb| {
                let aspect = parse_aspect(
                    self.chain_attr(&chain, "preserveAspectRatio", &tags)
                        .map_or("", |(_, v)| v),
                );
                (vb, aspect)
            });
        let source = chain
            .iter()
            .copied()
            .find(|&n| self.doc.is(n, "pattern") && self.doc.element_children(n).next().is_some());
        let mut root = Group::default();
        if let Some(source) = source {
            let mut inner = state.clone();
            inner.context = None;
            inner.depth += 1;
            if let Some((vb, _)) = view_box {
                inner.view_box = vb;
            }
            let mut children = Vec::new();
            self.convert_children(source, &inner, &mut children);
            root.children = children;
        }
        if root.children.is_empty() {
            return PaintServer::None;
        }
        PaintServer::Paint(Paint::Pattern(Arc::new(Pattern {
            id: self.doc.attr(node, "id").unwrap_or("").to_owned(),
            units,
            content_units,
            transform,
            rect: Rect::new(x, y, w, h),
            view_box,
            root,
        })))
    }
}

/// A `gradientTransform` / `patternTransform` value (`none` is not valid here).
fn parse_attr_transform(v: &str) -> Option<Transform> {
    if v.trim() == "none" {
        return None;
    }
    // A non-invertible transform is ignored like an invalid one.
    parse_transform(v).filter(|t| t.invert().is_some())
}
