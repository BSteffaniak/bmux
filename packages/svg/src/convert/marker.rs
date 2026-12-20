//! Markers: `marker-start`, `marker-mid` and `marker-end` instances on path vertices.

use std::sync::Arc;

use bmux_raster::path::Transform;

use crate::doc::NodeId;
use crate::tree::{ClipPath, Group, Node, PathNode, Rect, Units};
use crate::values::{
    Length, Seg, Unit, concat, parse_angle, parse_aspect, parse_length, parse_view_box, rotate,
    view_box_transform,
};

use super::{Axis, ContextPaint, Converter, State, rect_path_node};

/// A vertex with its marker orientation in degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Vertex {
    x: f32,
    y: f32,
    angle: f32,
}

type Dir = Option<(f32, f32)>;

fn dir(ax: f32, ay: f32, bx: f32, by: f32) -> Dir {
    let (dx, dy) = (bx - ax, by - ay);
    (dx.abs() > 1e-7 || dy.abs() > 1e-7).then_some((dx, dy))
}

fn first_dir(from: (f32, f32), points: &[(f32, f32)]) -> Dir {
    points.iter().find_map(|&(x, y)| dir(from.0, from.1, x, y))
}

fn angle_of(d: (f32, f32)) -> f32 {
    #[allow(clippy::cast_possible_truncation)]
    let a = libm::atan2(f64::from(d.1), f64::from(d.0)).to_degrees() as f32;
    a
}

fn bisect(a_in: Dir, a_out: Dir) -> f32 {
    match (a_in, a_out) {
        (Some(i), Some(o)) => {
            let ai = angle_of(i);
            let ao = angle_of(o);
            let mut half = (ao - ai) / 2.0;
            if half.abs() > 90.0 {
                half -= 180.0f32.copysign(half);
            }
            ai + half
        }
        (Some(d), None) | (None, Some(d)) => angle_of(d),
        (None, None) => 0.0,
    }
}

/// Every vertex of `segs` with its bisector orientation.
fn vertices(segs: &[Seg]) -> Vec<Vertex> {
    struct Raw {
        x: f32,
        y: f32,
        input: Dir,
        output: Dir,
    }
    let mut raw: Vec<Raw> = Vec::new();
    let mut cur = (0.0f32, 0.0f32);
    let mut start = (0.0f32, 0.0f32);
    let mut start_index = 0usize;
    let mut first_out: Dir = None;
    for s in segs {
        let (end, sdir, edir) = match *s {
            Seg::Move(x, y) => {
                raw.push(Raw {
                    x,
                    y,
                    input: None,
                    output: None,
                });
                start_index = raw.len() - 1;
                cur = (x, y);
                start = cur;
                first_out = None;
                continue;
            }
            Seg::Line(x, y) => {
                let d = dir(cur.0, cur.1, x, y);
                ((x, y), d, d)
            }
            Seg::Cubic(x1, y1, x2, y2, x, y) => (
                (x, y),
                first_dir(cur, &[(x1, y1), (x2, y2), (x, y)]),
                first_dir((x, y), &[(x2, y2), (x1, y1), cur]).map(|(dx, dy)| (-dx, -dy)),
            ),
            Seg::Quad(x1, y1, x, y) => (
                (x, y),
                first_dir(cur, &[(x1, y1), (x, y)]),
                first_dir((x, y), &[(x1, y1), cur]).map(|(dx, dy)| (-dx, -dy)),
            ),
            Seg::Close => {
                let closing = dir(cur.0, cur.1, start.0, start.1);
                let last_in = raw.last().and_then(|r| r.input);
                if let Some(last) = raw.last_mut()
                    && last.output.is_none()
                {
                    last.output = closing.or(first_out);
                }
                let input = closing.or(last_in);
                raw.push(Raw {
                    x: start.0,
                    y: start.1,
                    input,
                    output: first_out,
                });
                if let Some(r) = raw.get_mut(start_index) {
                    r.input = input;
                }
                cur = start;
                continue;
            }
        };
        if let Some(last) = raw.last_mut()
            && last.output.is_none()
        {
            last.output = sdir;
        }
        if first_out.is_none() {
            first_out = sdir;
        }
        raw.push(Raw {
            x: end.0,
            y: end.1,
            input: edir,
            output: None,
        });
        cur = end;
    }
    raw.into_iter()
        .map(|r| Vertex {
            x: r.x,
            y: r.y,
            angle: bisect(r.input, r.output),
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Start,
    Mid,
    End,
}

impl Converter<'_> {
    /// Append marker instances for a shape.
    pub fn convert_markers(
        &mut self,
        node: NodeId,
        segs: &[Seg],
        path: &PathNode,
        state: &State,
        out: &mut Vec<Node>,
    ) {
        let names = [
            ("marker-start", Kind::Start),
            ("marker-mid", Kind::Mid),
            ("marker-end", Kind::End),
        ];
        let targets: Vec<(NodeId, Kind)> = names
            .iter()
            .filter_map(|(name, kind)| {
                let v = self.doc.prop(node, name)?;
                let t = self.doc.resolve_ref(v)?;
                self.doc.is(t, "marker").then_some((t, *kind))
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let verts = vertices(segs);
        if verts.is_empty() {
            return;
        }
        let stroke_width = match self.doc.find(node, "stroke-width") {
            Some((at, v)) => parse_length(v).map_or(1.0, |l| {
                self.user_length(at, l, Axis::Diagonal, state, Units::UserSpaceOnUse)
            }),
            None => 1.0,
        };
        let context = ContextPaint {
            fill: path.fill.as_ref().map(|f| (f.paint.clone(), f.opacity)),
            stroke: path.stroke.as_ref().map(|s| (s.paint.clone(), s.opacity)),
        };
        for (marker, kind) in targets {
            if self.active.contains(&marker) {
                continue;
            }
            let indices: Vec<usize> = match kind {
                Kind::Start => vec![0],
                Kind::End => vec![verts.len() - 1],
                Kind::Mid => (1..verts.len().saturating_sub(1)).collect(),
            };
            for i in indices {
                let v = verts[i];
                self.active.insert(marker);
                let instance = self.marker_instance(marker, v, kind, stroke_width, &context, state);
                self.active.remove(&marker);
                if let Some(g) = instance {
                    out.push(Node::Group(Box::new(g)));
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)] // One linear pipeline; splitting it obscures the data flow.
    #[allow(clippy::similar_names)] // Paired coordinates (x / y, dx / dy) read best side by side.
    fn marker_instance(
        &mut self,
        marker: NodeId,
        v: Vertex,
        kind: Kind,
        stroke_width: f32,
        context: &ContextPaint,
        state: &State,
    ) -> Option<Group> {
        let three = Length::new(3.0, Unit::None);
        let mw = self.length_attr(marker, "markerWidth", Axis::X, state, three);
        let mh = self.length_attr(marker, "markerHeight", Axis::Y, state, three);
        if !(mw > 0.0 && mh > 0.0) {
            return None;
        }
        let view_box = self.doc.attr(marker, "viewBox").and_then(parse_view_box);
        let aspect = parse_aspect(self.doc.attr(marker, "preserveAspectRatio").unwrap_or(""));
        let vb_ts = view_box.map_or(Transform::IDENTITY, |vb| {
            view_box_transform(vb, aspect, mw, mh)
        });
        let content_box = view_box.unwrap_or_else(|| Rect::new(0.0, 0.0, mw, mh));
        let ref_coord = |c: &mut Self, name: &str, axis: Axis| -> f32 {
            let side = content_box;
            match c.doc.attr(marker, name).map(str::trim) {
                Some("left" | "top") => {
                    if axis == Axis::X {
                        side.x
                    } else {
                        side.y
                    }
                }
                Some("center") => {
                    if axis == Axis::X {
                        side.x + side.w / 2.0
                    } else {
                        side.y + side.h / 2.0
                    }
                }
                Some("right" | "bottom") => {
                    if axis == Axis::X {
                        side.right()
                    } else {
                        side.bottom()
                    }
                }
                Some(s) => parse_length(s).map_or(0.0, |l| {
                    let mut st = state.clone();
                    st.view_box = content_box;
                    c.user_length(marker, l, axis, &st, Units::UserSpaceOnUse)
                }),
                None => 0.0,
            }
        };
        let rx = ref_coord(self, "refX", Axis::X);
        let ry = ref_coord(self, "refY", Axis::Y);
        let (rxp, ryp) = vb_ts.apply(rx, ry);
        let angle = match self.doc.attr(marker, "orient").map(str::trim) {
            Some("auto") => v.angle,
            Some("auto-start-reverse") => {
                if kind == Kind::Start {
                    v.angle + 180.0
                } else {
                    v.angle
                }
            }
            Some(a) => parse_angle(a).unwrap_or(0.0),
            None => 0.0,
        };
        let scale = if self.doc.attr(marker, "markerUnits").map(str::trim) == Some("userSpaceOnUse")
        {
            1.0
        } else {
            stroke_width
        };
        let mut transform = Transform::translate(v.x, v.y);
        transform = concat(&transform, &rotate(angle));
        transform = concat(&transform, &Transform::scale(scale, scale));
        transform = concat(&transform, &Transform::translate(-rxp, -ryp));
        let mut inner = state.clone();
        inner.view_box = content_box;
        inner.context = Some(context.clone());
        inner.depth += 1;
        let mut children = Vec::new();
        self.convert_children(marker, &inner, &mut children);
        if children.is_empty() {
            return None;
        }
        let content = Group {
            transform: vb_ts,
            children,
            ..Group::default()
        };
        let overflow = self.doc.attr(marker, "overflow").map(str::trim);
        let clip = !matches!(overflow, Some("visible" | "auto"));
        let clip_path = clip.then(|| {
            // The clip is the viewport, which `vb_ts` maps the view box onto.
            let clip_rect = Rect::new(0.0, 0.0, mw, mh);
            Arc::new(ClipPath {
                id: String::new(),
                units: Units::UserSpaceOnUse,
                transform: Transform::IDENTITY,
                clip_path: None,
                root: Group {
                    children: vec![rect_path_node(clip_rect)],
                    ..Group::default()
                },
            })
        });
        Some(Group {
            transform,
            clip_path,
            children: vec![Node::Group(Box::new(content))],
            ..Group::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertex_angles_bisect_corners() {
        let segs = [
            Seg::Move(0.0, 0.0),
            Seg::Line(10.0, 0.0),
            Seg::Line(10.0, 10.0),
        ];
        let v = vertices(&segs);
        assert_eq!(v.len(), 3);
        assert!((v[0].angle - 0.0).abs() < 1e-4);
        assert!((v[1].angle - 45.0).abs() < 1e-4);
        assert!((v[2].angle - 90.0).abs() < 1e-4);
        let closed = [
            Seg::Move(0.0, 0.0),
            Seg::Line(10.0, 0.0),
            Seg::Line(10.0, 10.0),
            Seg::Close,
        ];
        let v = vertices(&closed);
        assert_eq!(v.len(), 4);
        // The start vertex bisects the closing segment and the first segment.
        assert!((v[0].angle - -67.5).abs() < 1e-3, "{}", v[0].angle);
    }
}
