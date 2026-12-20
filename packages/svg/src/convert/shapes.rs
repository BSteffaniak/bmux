//! Basic shapes and `<path>` geometry.

use crate::doc::NodeId;
use crate::tree::Node;
use crate::values::{Length, Seg, parse_length, parse_number_list, parse_path_data, segs_to_path};

use super::{Axis, Converter, State, paint_order_list};

/// The cubic Bézier circle constant.
const KAPPA: f32 = 0.552_284_8;

impl Converter<'_> {
    /// The geometry of a shape element as absolute segments.
    #[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
    pub fn shape_segments(&mut self, node: NodeId, state: &State) -> Option<Vec<Seg>> {
        let tag = self.doc.tag(node)?;
        let zero = Length::zero();
        match tag {
            "rect" => {
                let x = self.length_attr(node, "x", Axis::X, state, zero);
                let y = self.length_attr(node, "y", Axis::Y, state, zero);
                let w = self.length_attr(node, "width", Axis::X, state, zero);
                let h = self.length_attr(node, "height", Axis::Y, state, zero);
                if !(w > 0.0 && h > 0.0) {
                    return None;
                }
                let rx = self.auto_length(node, "rx", Axis::X, state);
                let ry = self.auto_length(node, "ry", Axis::Y, state);
                let (rx, ry) = match (rx, ry) {
                    (None, None) => (0.0, 0.0),
                    (Some(a), None) => (a, a),
                    (None, Some(b)) => (b, b),
                    (Some(a), Some(b)) => (a, b),
                };
                let rx = rx.clamp(0.0, w / 2.0);
                let ry = ry.clamp(0.0, h / 2.0);
                Some(rect_segments(x, y, w, h, rx, ry))
            }
            "circle" => {
                let cx = self.length_attr(node, "cx", Axis::X, state, zero);
                let cy = self.length_attr(node, "cy", Axis::Y, state, zero);
                let r = self.length_attr(node, "r", Axis::Diagonal, state, zero);
                (r > 0.0).then(|| ellipse_segments(cx, cy, r, r))
            }
            "ellipse" => {
                let cx = self.length_attr(node, "cx", Axis::X, state, zero);
                let cy = self.length_attr(node, "cy", Axis::Y, state, zero);
                let rx = self.auto_length(node, "rx", Axis::X, state);
                let ry = self.auto_length(node, "ry", Axis::Y, state);
                let (rx, ry) = match (rx, ry) {
                    (Some(a), Some(b)) => (a, b),
                    (Some(a), None) => (a, a),
                    (None, Some(b)) => (b, b),
                    (None, None) => return None,
                };
                (rx > 0.0 && ry > 0.0).then(|| ellipse_segments(cx, cy, rx, ry))
            }
            "line" => {
                let x1 = self.length_attr(node, "x1", Axis::X, state, zero);
                let y1 = self.length_attr(node, "y1", Axis::Y, state, zero);
                let x2 = self.length_attr(node, "x2", Axis::X, state, zero);
                let y2 = self.length_attr(node, "y2", Axis::Y, state, zero);
                Some(vec![Seg::Move(x1, y1), Seg::Line(x2, y2)])
            }
            "polyline" | "polygon" => {
                let n = parse_number_list(self.doc.attr(node, "points")?);
                if n.len() < 4 {
                    return None;
                }
                let mut segs = Vec::with_capacity(n.len() / 2 + 1);
                for (i, p) in n.as_chunks::<2>().0.iter().enumerate() {
                    segs.push(if i == 0 {
                        Seg::Move(p[0], p[1])
                    } else {
                        Seg::Line(p[0], p[1])
                    });
                }
                if tag == "polygon" {
                    segs.push(Seg::Close);
                }
                Some(segs)
            }
            "path" => {
                let d = self.doc.attr(node, "d")?.trim();
                let d = d
                    .strip_prefix("path(")
                    .and_then(|r| r.strip_suffix(')'))
                    .map_or(d, |r| r.trim().trim_matches(['"', '\'']));
                let segs = parse_path_data(d);
                (segs.len() >= 2).then_some(segs)
            }
            _ => None,
        }
    }

    /// A length attribute that may be `auto` (returns `None` for auto, missing or
    /// negative values).
    fn auto_length(&mut self, node: NodeId, name: &str, axis: Axis, state: &State) -> Option<f32> {
        let l = parse_length(self.doc.attr(node, name)?)?;
        if l.n < 0.0 {
            return None;
        }
        Some(self.user_length(node, l, axis, state, crate::tree::Units::UserSpaceOnUse))
    }

    /// Convert a shape (with its markers) into path nodes.
    pub fn convert_shape(&mut self, node: NodeId, state: &State, out: &mut Vec<Node>) {
        let Some(segs) = self.shape_segments(node, state) else {
            return;
        };
        let path = segs_to_path(&segs);
        let Some(p) = self.path_node(node, state, path) else {
            return;
        };
        // SVG 2: every shape takes markers.
        let has_markers = !state.in_clip;
        let order = paint_order_list(self.doc.prop(node, "paint-order"));
        let mut marker_nodes = Vec::new();
        if has_markers {
            self.convert_markers(node, &segs, &p, state, &mut marker_nodes);
        }
        match order.iter().position(|w| *w == "markers") {
            Some(0) => {
                out.append(&mut marker_nodes);
                out.push(Node::Path(Box::new(p)));
            }
            Some(1) if !marker_nodes.is_empty() => {
                // Markers between fill and stroke: split the path.
                let mut first = p.clone();
                let mut second = p;
                if order[0] == "fill" {
                    first.stroke = None;
                    second.fill = None;
                } else {
                    first.fill = None;
                    second.stroke = None;
                }
                second.id = String::new();
                out.push(Node::Path(Box::new(first)));
                out.append(&mut marker_nodes);
                out.push(Node::Path(Box::new(second)));
            }
            // Invisible and unpainted shapes still contribute to bounding boxes.
            _ => {
                out.push(Node::Path(Box::new(p)));
                out.append(&mut marker_nodes);
            }
        }
    }
}

#[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
fn rect_segments(x: f32, y: f32, w: f32, h: f32, rx: f32, ry: f32) -> Vec<Seg> {
    if rx <= 0.0 || ry <= 0.0 {
        return vec![
            Seg::Move(x, y),
            Seg::Line(x + w, y),
            Seg::Line(x + w, y + h),
            Seg::Line(x, y + h),
            Seg::Close,
        ];
    }
    let (kx, ky) = (rx * KAPPA, ry * KAPPA);
    let (r, b) = (x + w, y + h);
    vec![
        Seg::Move(x + rx, y),
        Seg::Line(r - rx, y),
        Seg::Cubic(r - rx + kx, y, r, y + ry - ky, r, y + ry),
        Seg::Line(r, b - ry),
        Seg::Cubic(r, b - ry + ky, r - rx + kx, b, r - rx, b),
        Seg::Line(x + rx, b),
        Seg::Cubic(x + rx - kx, b, x, b - ry + ky, x, b - ry),
        Seg::Line(x, y + ry),
        Seg::Cubic(x, y + ry - ky, x + rx - kx, y, x + rx, y),
        Seg::Close,
    ]
}

fn ellipse_segments(cx: f32, cy: f32, rx: f32, ry: f32) -> Vec<Seg> {
    let (kx, ky) = (rx * KAPPA, ry * KAPPA);
    vec![
        Seg::Move(cx + rx, cy),
        Seg::Cubic(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry),
        Seg::Cubic(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy),
        Seg::Cubic(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry),
        Seg::Cubic(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy),
        Seg::Close,
    ]
}
