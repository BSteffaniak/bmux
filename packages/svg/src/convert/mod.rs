//! Conversion from the styled document to the render [`Tree`].

mod effects;
mod image;
mod marker;
mod paint;
mod shapes;
mod text;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bmux_raster::path::{FillRule, LineCap, LineJoin, Path, Transform};

use crate::doc::{Doc, NodeId};
use crate::tree::{
    BlendMode, ClipPath, Fill, Filter, Group, Mask, Node, Paint, PaintOrder, PathNode, Rect, Size,
    Stroke, Units,
};
use crate::values::{
    self, Color, ColorValue, Length, PaintValue, Unit, concat, parse_aspect, parse_length,
    parse_number, parse_paint, parse_transform, parse_view_box, view_box_transform,
};
use crate::{Error, Options, Tree};

/// Which viewport dimension a percentage refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    X,
    Y,
    Diagonal,
}

/// Paint for `context-fill` / `context-stroke`.
#[derive(Debug, Clone, Default)]
pub struct ContextPaint {
    pub fill: Option<(Paint, f32)>,
    pub stroke: Option<(Paint, f32)>,
}

/// Per-element conversion state.
#[derive(Debug, Clone)]
pub struct State {
    /// The nearest viewport, for percentages.
    pub view_box: Rect,
    /// `width` / `height` from a referencing `<use>` for `<svg>` / `<symbol>`.
    pub use_size: (Option<f32>, Option<f32>),
    /// Paint `context-fill` / `context-stroke` resolve to.
    pub context: Option<ContextPaint>,
    /// Inside a `<clipPath>`: geometry only.
    pub in_clip: bool,
    /// Element nesting depth.
    pub depth: usize,
}

pub struct Converter<'a> {
    pub doc: &'a Doc,
    pub opt: &'a Options,
    pub nesting: u32,
    paints: BTreeMap<NodeId, Option<Paint>>,
    clips: BTreeMap<NodeId, Option<Arc<ClipPath>>>,
    masks: BTreeMap<NodeId, Option<Arc<Mask>>>,
    filters: BTreeMap<NodeId, Option<Arc<Filter>>>,
    /// Resources being converted (recursion guard).
    active: BTreeSet<NodeId>,
    font_sizes: BTreeMap<NodeId, f32>,
}

/// Elements that are never rendered directly.
const NON_RENDERING: &[&str] = &[
    "clipPath",
    "defs",
    "desc",
    "filter",
    "linearGradient",
    "marker",
    "mask",
    "metadata",
    "pattern",
    "radialGradient",
    "script",
    "style",
    "symbol",
    "title",
];

pub fn convert(doc: &Doc, opt: &Options, nesting: u32) -> Result<Tree, Error> {
    let root = 0;
    if !doc.is(root, "svg") {
        return Err(Error::NotAnSvg);
    }
    let mut c = Converter {
        doc,
        opt,
        nesting,
        paints: BTreeMap::new(),
        clips: BTreeMap::new(),
        masks: BTreeMap::new(),
        filters: BTreeMap::new(),
        active: BTreeSet::new(),
        font_sizes: BTreeMap::new(),
    };
    let view_box = doc.attr(root, "viewBox").and_then(parse_view_box);
    let default = opt.default_size;
    let initial = State {
        view_box: view_box
            .unwrap_or_else(|| Rect::new(0.0, 0.0, default.width(), default.height())),
        use_size: (None, None),
        context: None,
        in_clip: false,
        depth: 0,
    };
    let size = c.root_size(root, view_box, &initial)?;
    let view_box_rect =
        view_box.unwrap_or_else(|| Rect::new(0.0, 0.0, size.width(), size.height()));
    let state = State {
        view_box: view_box_rect,
        ..initial
    };
    let mut root_group = Group {
        id: doc.attr(root, "id").unwrap_or("").to_owned(),
        ..Group::default()
    };
    if let Some(vb) = view_box {
        let aspect = parse_aspect(doc.attr(root, "preserveAspectRatio").unwrap_or(""));
        root_group.transform = view_box_transform(vb, aspect, size.width(), size.height());
    }
    // The root's own `transform` applies after the viewBox mapping.
    // The outermost svg has a CSS box: its transform-origin defaults to its centre.
    let root_ts = doc
        .attr(root, "transform")
        .and_then(parse_transform)
        .map_or(Transform::IDENTITY, |ts| {
            let px = Rect::new(0.0, 0.0, size.width(), size.height());
            if doc.attr(root, "transform-origin").is_some() {
                c.apply_origin(root, ts, px, &state, Units::UserSpaceOnUse)
            } else {
                let (cx, cy) = (size.width() / 2.0, size.height() / 2.0);
                concat(
                    &Transform::translate(cx, cy),
                    &concat(&ts, &Transform::translate(-cx, -cy)),
                )
            }
        });
    root_group.transform = concat(&root_ts, &root_group.transform);
    if let Some(color) = c
        .doc
        .attr(root, crate::css::CSS_BACKGROUND_COLOR)
        .and_then(values::parse_color)
    {
        let color = match color {
            ColorValue::Color(c) => c,
            ColorValue::CurrentColor => c.current_color(root),
        };
        if let Node::Path(mut p) = rect_path_node(view_box_rect) {
            if let Some(f) = &mut p.fill {
                f.paint = Paint::Color(color);
            }
            root_group.children.push(Node::Path(p));
        }
    }
    let mut children = Vec::new();
    if c.is_displayed(root) && c.passes_conditions(root) {
        c.convert_element_group(root, &state, &mut children, true);
    }
    root_group.children.extend(children);
    Ok(Tree::new(size, view_box_rect, root_group, &opt.limits))
}

impl Tree {
    pub(crate) const fn new(
        size: Size,
        view_box: Rect,
        root: Group,
        limits: &crate::Limits,
    ) -> Self {
        Self {
            size,
            view_box,
            root,
            max_layer_pixels: limits.max_layer_pixels,
            max_filter_pixels: limits.max_filter_pixels,
        }
    }

    pub(crate) const fn layer_limits(&self) -> (u64, u64) {
        (self.max_layer_pixels, self.max_filter_pixels)
    }
}

impl Converter<'_> {
    fn root_size(
        &mut self,
        root: NodeId,
        view_box: Option<Rect>,
        state: &State,
    ) -> Result<Size, Error> {
        let dim =
            |c: &mut Self, name: &str, axis: Axis, vb_side: Option<f32>, default: f32| -> f32 {
                match c.doc.attr(root, name).and_then(parse_length) {
                    Some(l) if l.unit == Unit::Percent => {
                        vb_side.map_or(default, |s| s * l.n / 100.0)
                    }
                    Some(l) => c.user_length(root, l, axis, state, Units::UserSpaceOnUse),
                    None => vb_side.unwrap_or(default),
                }
            };
        let has_w = self
            .doc
            .attr(root, "width")
            .and_then(parse_length)
            .is_some();
        let has_h = self
            .doc
            .attr(root, "height")
            .and_then(parse_length)
            .is_some();
        let d = self.opt.default_size;
        let mut w = dim(self, "width", Axis::X, view_box.map(|v| v.w), d.width());
        let mut h = dim(self, "height", Axis::Y, view_box.map(|v| v.h), d.height());
        if let Some(vb) = view_box {
            if has_w && !has_h {
                h = w * vb.h / vb.w;
            } else if has_h && !has_w {
                w = h * vb.w / vb.h;
            }
        }
        Size::from_wh(w, h).ok_or(Error::InvalidSize)
    }

    // ----- Units -----------------------------------------------------------------------

    /// The computed `font-size` of `node` in user units.
    pub fn font_size(&mut self, node: NodeId) -> f32 {
        if let Some(&s) = self.font_sizes.get(&node) {
            return s;
        }
        let parent = self
            .doc
            .parent(node)
            .map_or(self.opt.font_size, |p| self.font_size(p));
        let size = match self.doc.attr(node, "font-size").map(str::trim) {
            None | Some("inherit") => parent,
            Some(v) => {
                let medium = self.opt.font_size;
                let keyword = match v {
                    "xx-small" => Some(medium * 3.0 / 5.0),
                    "x-small" => Some(medium * 3.0 / 4.0),
                    "small" => Some(medium * 8.0 / 9.0),
                    "medium" => Some(medium),
                    "large" => Some(medium * 6.0 / 5.0),
                    "x-large" => Some(medium * 3.0 / 2.0),
                    "xx-large" => Some(medium * 2.0),
                    "xxx-large" => Some(medium * 3.0),
                    "larger" => Some(parent * 1.2),
                    "smaller" => Some(parent / 1.2),
                    _ => None,
                };
                keyword.unwrap_or_else(|| {
                    parse_length(v).map_or(parent, |l| match l.unit {
                        Unit::Em => l.n * parent,
                        Unit::Ex => l.n * parent / 2.0,
                        Unit::Percent => l.n * parent / 100.0,
                        _ => self.absolute(l),
                    })
                })
            }
        };
        let size = if size.is_finite() {
            size.max(0.0)
        } else {
            parent
        };
        self.font_sizes.insert(node, size);
        size
    }

    /// An absolute or unitless length in user units.
    fn absolute(&self, l: Length) -> f32 {
        let dpi = self.opt.dpi;
        match l.unit {
            Unit::None | Unit::Px | Unit::Em | Unit::Ex | Unit::Percent => l.n,
            Unit::In => l.n * dpi,
            Unit::Cm => l.n * dpi / 2.54,
            Unit::Mm => l.n * dpi / 25.4,
            Unit::Pt => l.n * dpi / 72.0,
            Unit::Pc => l.n * dpi / 6.0,
        }
    }

    /// A length in user units (or bounding-box fractions for `ObjectBoundingBox`).
    pub fn user_length(
        &mut self,
        node: NodeId,
        l: Length,
        axis: Axis,
        state: &State,
        units: Units,
    ) -> f32 {
        match l.unit {
            Unit::Em => l.n * self.font_size(node),
            Unit::Ex => l.n * self.font_size(node) / 2.0,
            Unit::Percent => {
                if units == Units::ObjectBoundingBox {
                    l.n / 100.0
                } else {
                    let vb = state.view_box;
                    let base = match axis {
                        Axis::X => vb.w,
                        Axis::Y => vb.h,
                        Axis::Diagonal => (vb.w.mul_add(vb.w, vb.h * vb.h) / 2.0).sqrt(),
                    };
                    base * l.n / 100.0
                }
            }
            _ => self.absolute(l),
        }
    }

    /// The attribute `name` of `node` as a length in user units, or `default`.
    pub fn length_attr(
        &mut self,
        node: NodeId,
        name: &str,
        axis: Axis,
        state: &State,
        default: Length,
    ) -> f32 {
        let l = self
            .doc
            .attr(node, name)
            .and_then(parse_length)
            .unwrap_or(default);
        self.user_length(node, l, axis, state, Units::UserSpaceOnUse)
    }

    /// An inherited property `name` as a length.
    pub fn length_prop(
        &mut self,
        node: NodeId,
        name: &str,
        axis: Axis,
        state: &State,
    ) -> Option<f32> {
        let (at, v) = self.doc.find(node, name)?;
        let l = parse_length(v)?;
        Some(self.user_length(at, l, axis, state, Units::UserSpaceOnUse))
    }

    /// A number property in 0..=1 (`opacity`-like; percentages allowed).
    pub fn opacity_prop(&self, node: NodeId, name: &str) -> f32 {
        self.doc
            .prop(node, name)
            .and_then(parse_opacity)
            .unwrap_or(1.0)
    }

    // ----- Elements ----------------------------------------------------------------------

    /// Whether `node` passes conditional processing (`systemLanguage`,
    /// `requiredExtensions`).
    pub fn passes_conditions(&self, node: NodeId) -> bool {
        if let Some(ext) = self.doc.attr(node, "requiredExtensions")
            && !ext.trim().is_empty()
        {
            return false;
        }
        if self
            .doc
            .attrs(node)
            .is_some_and(|a| a.contains_key("requiredExtensions"))
            && self
                .doc
                .attr(node, "requiredExtensions")
                .is_some_and(|e| e.trim().is_empty())
        {
            return false;
        }
        if let Some(langs) = self.doc.attr(node, "systemLanguage") {
            let wanted: Vec<&str> = langs.split(',').map(str::trim).collect();
            return wanted.iter().any(|w| {
                !w.is_empty()
                    && self.opt.languages.iter().any(|l| {
                        let l = l.as_str();
                        l.eq_ignore_ascii_case(w)
                            || (w.len() < l.len()
                                && l[..w.len()].eq_ignore_ascii_case(w)
                                && l.as_bytes()[w.len()] == b'-')
                            || (l.len() < w.len()
                                && w[..l.len()].eq_ignore_ascii_case(l)
                                && w.as_bytes()[l.len()] == b'-')
                    })
            });
        }
        true
    }

    fn is_displayed(&self, node: NodeId) -> bool {
        self.doc.attr(node, "display").map(str::trim) != Some("none")
    }

    /// Convert `node`'s children into `out`.
    pub fn convert_children(&mut self, node: NodeId, state: &State, out: &mut Vec<Node>) {
        let children: Vec<NodeId> = self.doc.element_children(node).collect();
        for c in children {
            self.convert_element(c, state, out);
        }
    }

    /// Convert one element (and its subtree) into `out`.
    pub fn convert_element(&mut self, node: NodeId, state: &State, out: &mut Vec<Node>) {
        let Some(tag) = self.doc.tag(node) else {
            return;
        };
        if NON_RENDERING.contains(&tag)
            || !self.is_displayed(node)
            || !self.passes_conditions(node)
            || state.depth > self.opt.limits.max_depth
        {
            return;
        }
        if state.in_clip {
            self.convert_clip_child(node, state, out);
            return;
        }
        match tag {
            "g" | "a" | "switch" | "use" | "svg" => {
                self.convert_element_group(node, state, out, false);
            }
            "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" | "path" | "text"
            | "image" => {
                self.with_group(node, state, out, |c, state, out| {
                    c.convert_leaf(node, state, out);
                });
            }
            _ => {}
        }
    }

    /// Convert a shape, text or image without its group effects.
    fn convert_leaf(&mut self, node: NodeId, state: &State, out: &mut Vec<Node>) {
        match self.doc.tag(node) {
            Some("text") => self.convert_text(node, state, out),
            Some("image") => self.convert_image(node, state, out),
            Some(_) => self.convert_shape(node, state, out),
            None => {}
        }
    }

    /// Children of `clipPath`: shapes, text and `use` of those, geometry only.
    fn convert_clip_child(&mut self, node: NodeId, state: &State, out: &mut Vec<Node>) {
        let tag = self.doc.tag(node).unwrap_or("");
        match tag {
            "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" | "path" | "text" => {
                self.with_group(node, state, out, |c, state, out| {
                    c.convert_leaf(node, state, out);
                });
            }
            "use" => {
                let Some(&target) = self.doc.children(node).first() else {
                    return;
                };
                let target_tag = self.doc.tag(target).unwrap_or("");
                if !matches!(
                    target_tag,
                    "rect"
                        | "circle"
                        | "ellipse"
                        | "line"
                        | "polyline"
                        | "polygon"
                        | "path"
                        | "text"
                ) || !self.is_displayed(target)
                {
                    return;
                }
                self.with_group(node, state, out, |c, state, out| {
                    let x = c.length_attr(node, "x", Axis::X, state, Length::zero());
                    let y = c.length_attr(node, "y", Axis::Y, state, Length::zero());
                    let mut inner = Vec::new();
                    c.with_group(target, state, &mut inner, |c, state, out| {
                        c.convert_leaf(target, state, out);
                    });
                    if !inner.is_empty() {
                        out.push(Node::Group(Box::new(Group {
                            transform: Transform::translate(x, y),
                            children: inner,
                            ..Group::default()
                        })));
                    }
                });
            }
            _ => {}
        }
    }

    /// Structural elements: `g`, `a`, `switch`, `use`, nested and root `svg`.
    fn convert_element_group(
        &mut self,
        node: NodeId,
        state: &State,
        out: &mut Vec<Node>,
        is_root: bool,
    ) {
        let mut state = state.clone();
        state.depth += 1;
        let tag = self.doc.tag(node).unwrap_or("");
        if is_root {
            // The root's effects apply around its content; its viewBox transform is applied
            // by the caller.
            self.with_group(node, &state, out, |c, state, out| {
                c.convert_children(node, state, out);
            });
            return;
        }
        match tag {
            "g" | "a" => {
                self.with_group(node, &state, out, |c, state, out| {
                    c.convert_children(node, state, out);
                });
            }
            "switch" => {
                let chosen = self.doc.element_children(node).find(|&c| {
                    self.passes_conditions(c)
                        && matches!(
                            self.doc.tag(c),
                            Some(
                                "g" | "a"
                                    | "switch"
                                    | "use"
                                    | "svg"
                                    | "rect"
                                    | "circle"
                                    | "ellipse"
                                    | "line"
                                    | "polyline"
                                    | "polygon"
                                    | "path"
                                    | "text"
                                    | "image"
                                    | "foreignObject"
                            )
                        )
                });
                if let Some(child) = chosen {
                    self.with_group(node, &state, out, |c, state, out| {
                        c.convert_element(child, state, out);
                    });
                }
            }
            "use" => self.convert_use(node, &state, out),
            "svg" => {
                self.with_group(node, &state, out, |c, state, out| {
                    c.convert_viewport(node, state, out);
                });
            }
            _ => {}
        }
    }

    fn convert_use(&mut self, node: NodeId, state: &State, out: &mut Vec<Node>) {
        let Some(&target) = self.doc.children(node).first() else {
            return;
        };
        if !self.passes_conditions(target) {
            return;
        }
        self.with_group(node, state, out, |c, state, out| {
            let x = c.length_attr(node, "x", Axis::X, state, Length::zero());
            let y = c.length_attr(node, "y", Axis::Y, state, Length::zero());
            let mut inner_state = state.clone();
            let fill = c.resolve_fill(node, state).map(|f| (f.paint, f.opacity));
            let stroke = c.resolve_stroke(node, state).map(|s| (s.paint, s.opacity));
            inner_state.context = Some(ContextPaint { fill, stroke });
            let w = c.doc.attr(node, "width").and_then(parse_length);
            let h = c.doc.attr(node, "height").and_then(parse_length);
            inner_state.use_size = (
                w.map(|l| c.user_length(node, l, Axis::X, state, Units::UserSpaceOnUse)),
                h.map(|l| c.user_length(node, l, Axis::Y, state, Units::UserSpaceOnUse)),
            );
            let mut inner = Vec::new();
            if let Some("symbol" | "svg") = c.doc.tag(target) {
                if c.is_displayed(target) {
                    c.with_group(target, &inner_state, &mut inner, |c, state, out| {
                        c.convert_viewport(target, state, out);
                    });
                }
            } else {
                inner_state.use_size = (None, None);
                c.convert_element(target, &inner_state, &mut inner);
            }
            if inner.is_empty() {
                return;
            }
            if x == 0.0 && y == 0.0 {
                out.extend(inner);
            } else {
                out.push(Node::Group(Box::new(Group {
                    transform: Transform::translate(x, y),
                    children: inner,
                    ..Group::default()
                })));
            }
        });
    }

    /// A nested `<svg>` or a `<symbol>` instantiated by `<use>`: a new viewport.
    fn convert_viewport(&mut self, node: NodeId, state: &State, out: &mut Vec<Node>) {
        let is_symbol = self.doc.is(node, "symbol");
        let full = Length::new(100.0, Unit::Percent);
        let x = self.length_attr(node, "x", Axis::X, state, Length::zero());
        let y = self.length_attr(node, "y", Axis::Y, state, Length::zero());
        let w = state
            .use_size
            .0
            .unwrap_or_else(|| self.length_attr(node, "width", Axis::X, state, full));
        let h = state
            .use_size
            .1
            .unwrap_or_else(|| self.length_attr(node, "height", Axis::Y, state, full));
        if !(w > 0.0 && h > 0.0) {
            return;
        }
        let view_box = self.doc.attr(node, "viewBox").and_then(parse_view_box);
        let aspect = parse_aspect(self.doc.attr(node, "preserveAspectRatio").unwrap_or(""));
        let mut inner_state = state.clone();
        inner_state.use_size = (None, None);
        inner_state.view_box = view_box.unwrap_or_else(|| Rect::new(0.0, 0.0, w, h));
        let mut transform = Transform::translate(x, y);
        if let Some(vb) = view_box {
            transform = concat(&transform, &view_box_transform(vb, aspect, w, h));
        }
        let mut children = Vec::new();
        self.convert_children(node, &inner_state, &mut children);
        if children.is_empty() {
            return;
        }
        let inner = Group {
            transform,
            children,
            ..Group::default()
        };
        let clip = self.clips_overflow(node);
        let _ = is_symbol;
        if clip {
            let rect = Rect::new(x, y, w, h);
            let clip_path = ClipPath {
                id: String::new(),
                units: Units::UserSpaceOnUse,
                transform: Transform::IDENTITY,
                clip_path: None,
                root: Group {
                    children: vec![rect_path_node(rect)],
                    ..Group::default()
                },
            };
            out.push(Node::Group(Box::new(Group {
                clip_path: Some(Arc::new(clip_path)),
                children: vec![Node::Group(Box::new(inner))],
                ..Group::default()
            })));
        } else {
            out.push(Node::Group(Box::new(inner)));
        }
    }

    /// Whether a viewport element (`svg`, `symbol`, `marker`, `pattern`) clips its content:
    /// `overflow` defaults to hidden there, and `inherit` takes the parent's value (whose
    /// initial value is visible).
    pub fn clips_overflow(&self, node: NodeId) -> bool {
        let value = match self.doc.attr(node, "overflow").map(str::trim) {
            None => "hidden",
            Some("inherit") => self
                .doc
                .parent(node)
                .and_then(|p| self.doc.prop(p, "overflow"))
                .unwrap_or("visible"),
            Some(v) => v,
        };
        !matches!(value, "visible" | "auto")
    }

    /// The element's own transform, with `transform-origin` applied.
    pub fn element_transform(&mut self, node: NodeId, state: &State) -> Transform {
        let Some(ts) = self.doc.attr(node, "transform").and_then(parse_transform) else {
            return Transform::IDENTITY;
        };
        if self.doc.is(node, "symbol") {
            // SVG 1.1 has no transform on symbols (resvg ignores it too).
            return Transform::IDENTITY;
        }
        let reference = Rect::new(0.0, 0.0, state.view_box.w, state.view_box.h);
        self.apply_origin(node, ts, reference, state, Units::UserSpaceOnUse)
    }

    /// `ts` about the `transform-origin` of `node` within `reference`.
    pub fn apply_origin(
        &mut self,
        node: NodeId,
        ts: Transform,
        reference: Rect,
        state: &State,
        units: Units,
    ) -> Transform {
        let Some(origin) = self.doc.attr(node, "transform-origin").map(str::to_owned) else {
            return ts;
        };
        let words: Vec<&str> = origin.split_ascii_whitespace().collect();
        let is_y = |w: &str| matches!(w, "top" | "bottom");
        let is_x = |w: &str| matches!(w, "left" | "right");
        let (wx, wy) = match words.as_slice() {
            [] => return ts,
            [w] if is_y(w) => ("center", *w),
            [w] => (*w, "center"),
            [a, b, ..] if is_y(a) || is_x(b) => (*b, *a),
            [a, b, ..] => (*a, *b),
        };
        let coord = |c: &mut Self, w: &str, axis: Axis| -> f32 {
            let (start, side) = if axis == Axis::X {
                (reference.x, reference.w)
            } else {
                (reference.y, reference.h)
            };
            match w {
                "left" | "top" => start,
                "center" => side.mul_add(0.5, start),
                "right" | "bottom" => start + side,
                _ => parse_length(w).map_or(start, |l| {
                    if l.unit == Unit::Percent {
                        side.mul_add(l.n / 100.0, start)
                    } else {
                        start + c.user_length(node, l, axis, state, units)
                    }
                }),
            }
        };
        let ox = coord(self, wx, Axis::X);
        let oy = coord(self, wy, Axis::Y);
        concat(
            &Transform::translate(ox, oy),
            &concat(&ts, &Transform::translate(-ox, -oy)),
        )
    }

    /// Wrap `build`'s output in a group carrying `node`'s transform, opacity, clip path,
    /// mask, filter and blend mode. Nothing is emitted when a required resource is invalid.
    pub fn with_group(
        &mut self,
        node: NodeId,
        state: &State,
        out: &mut Vec<Node>,
        build: impl FnOnce(&mut Self, &State, &mut Vec<Node>),
    ) {
        // The root's transform is applied around its viewBox mapping by `convert`.
        let transform = if node == 0 {
            Transform::IDENTITY
        } else {
            self.element_transform(node, state)
        };
        if !is_invertible(&transform) {
            return;
        }
        let in_clip = state.in_clip;
        let opacity = if in_clip {
            1.0
        } else {
            self.doc
                .attr(node, "opacity")
                .and_then(parse_opacity)
                .unwrap_or(1.0)
        };
        let clip_path = match self.effect_ref(node, "clip-path", "clipPath") {
            Some(target) => match self.convert_clip_path(target, state) {
                Some(c) => Some(c),
                None => return,
            },
            None => None,
        };
        let (mask, filters, blend_mode, isolate) = if in_clip {
            (None, Vec::new(), BlendMode::Normal, false)
        } else {
            let mask = match self.effect_ref(node, "mask", "mask") {
                Some(target) => match self.convert_mask(target, state) {
                    Some(m) => Some(self.apply_mask_mode(node, m)),
                    None => return,
                },
                None => None,
            };
            let filters = match self.doc.attr(node, "filter").map(str::trim) {
                None | Some("none" | "") => Vec::new(),
                Some(v) => match self.convert_filters(node, v, state) {
                    Some(f) => f,
                    None => return,
                },
            };
            let blend = parse_blend_mode(
                self.doc
                    .attr(node, crate::css::CSS_MIX_BLEND_MODE)
                    .unwrap_or(""),
            );
            let isolate = self
                .doc
                .attr(node, crate::css::CSS_ISOLATION)
                .map(str::trim)
                == Some("isolate");
            (mask, filters, blend, isolate)
        };
        let mut children = Vec::new();
        build(self, state, &mut children);
        if children.is_empty() && filters.is_empty() {
            return;
        }
        let id = self.doc.attr(node, "id").unwrap_or("").to_owned();
        let group = Group {
            id,
            transform,
            opacity,
            blend_mode,
            isolate,
            clip_path,
            mask,
            filters,
            children,
            bbox_exempt: false,
        };
        let trivial = !group.needs_layer() && group.transform == Transform::IDENTITY;
        if trivial && group.id.is_empty() {
            out.extend(group.children);
        } else {
            out.push(Node::Group(Box::new(group)));
        }
    }

    /// The element a `clip-path` / `mask` property names. Missing targets, targets of the
    /// wrong kind and recursive references are ignored (the property has no effect), as
    /// browsers do.
    pub fn effect_ref(&self, node: NodeId, property: &str, tag: &str) -> Option<NodeId> {
        let v = self.doc.attr(node, property)?.trim();
        if v == "none" {
            return None;
        }
        let target = self.doc.resolve_ref(v)?;
        (self.doc.is(target, tag) && !self.active.contains(&target)).then_some(target)
    }

    /// Apply the masked element's `mask-mode` to its mask.
    pub fn apply_mask_mode(&self, node: NodeId, mask: Arc<Mask>) -> Arc<Mask> {
        let mode = self.doc.attr(node, crate::css::CSS_MASK_MODE).unwrap_or("");
        if !mode
            .split(',')
            .all(|m| matches!(m.trim(), "alpha" | "luminance" | "match-source"))
        {
            return mask;
        }
        let kind = match mode.split(',').next().map(str::trim) {
            Some("alpha") => crate::tree::MaskType::Alpha,
            Some("luminance") => crate::tree::MaskType::Luminance,
            _ => return mask,
        };
        if mask.kind == kind {
            return mask;
        }
        let mut m = (*mask).clone();
        m.kind = kind;
        Arc::new(m)
    }

    // ----- Fill and stroke ----------------------------------------------------------------

    /// The fill of `node`, if it paints.
    pub fn resolve_fill(&mut self, node: NodeId, state: &State) -> Option<Fill> {
        let rule = parse_fill_rule(self.doc.prop(node, "fill-rule"));
        if state.in_clip {
            let rule = parse_fill_rule(self.doc.prop(node, "clip-rule"));
            return Some(Fill {
                paint: Paint::Color(Color::BLACK),
                opacity: 1.0,
                rule,
            });
        }
        let black = PaintValue::Color(ColorValue::Color(Color::BLACK));
        let value = self
            .doc
            .prop(node, "fill")
            .and_then(parse_paint)
            .unwrap_or(black);
        let opacity = self.opacity_prop(node, "fill-opacity");
        let (paint, extra) = self.resolve_paint(node, &value, state)?;
        Some(Fill {
            paint,
            opacity: opacity * extra,
            rule,
        })
    }

    /// The stroke of `node`, if it paints.
    pub fn resolve_stroke(&mut self, node: NodeId, state: &State) -> Option<Stroke> {
        if state.in_clip {
            return None;
        }
        let value = parse_paint(self.doc.prop(node, "stroke")?)?;
        let width = match self.doc.find(node, "stroke-width") {
            Some((at, v)) => parse_length(v).map_or(1.0, |l| {
                self.user_length(at, l, Axis::Diagonal, state, Units::UserSpaceOnUse)
            }),
            None => 1.0,
        };
        if !(width > 0.0 && width.is_finite()) {
            return None;
        }
        let opacity = self.opacity_prop(node, "stroke-opacity");
        let (paint, extra) = self.resolve_paint(node, &value, state)?;
        let cap = match self.doc.prop(node, "stroke-linecap") {
            Some("round") => LineCap::Round,
            Some("square") => LineCap::Square,
            _ => LineCap::Butt,
        };
        let join = match self.doc.prop(node, "stroke-linejoin") {
            Some("round") => LineJoin::Round,
            Some("bevel") => LineJoin::Bevel,
            _ => LineJoin::Miter,
        };
        let miter_limit = self
            .doc
            .prop(node, "stroke-miterlimit")
            .and_then(parse_number)
            .filter(|m| *m >= 1.0)
            .unwrap_or(4.0);
        let mut dasharray = Vec::new();
        if let Some((at, v)) = self.doc.find(node, "stroke-dasharray")
            && v != "none"
        {
            let lengths = values::parse_length_list(v);
            let mut ok = !lengths.is_empty();
            for l in lengths {
                let d = self.user_length(at, l, Axis::Diagonal, state, Units::UserSpaceOnUse);
                if d < 0.0 || !d.is_finite() {
                    ok = false;
                    break;
                }
                dasharray.push(d);
            }
            if dasharray.len() % 2 == 1 {
                let copy = dasharray.clone();
                dasharray.extend(copy);
            }
            let sum: f32 = dasharray.iter().sum();
            if !ok || sum <= 0.0 {
                dasharray.clear();
            }
        }
        let dashoffset = self
            .length_prop(node, "stroke-dashoffset", Axis::Diagonal, state)
            .unwrap_or(0.0);
        Some(Stroke {
            paint,
            opacity: opacity * extra,
            width,
            cap,
            join,
            miter_limit,
            dasharray,
            dashoffset,
        })
    }

    /// Resolve a paint value; the extra factor multiplies the opacity (context paints carry
    /// their own).
    fn resolve_paint(
        &mut self,
        node: NodeId,
        value: &PaintValue,
        state: &State,
    ) -> Option<(Paint, f32)> {
        match value {
            PaintValue::None => None,
            PaintValue::Color(ColorValue::Color(c)) => Some((Paint::Color(*c), 1.0)),
            PaintValue::Color(ColorValue::CurrentColor) => {
                Some((Paint::Color(self.current_color(node)), 1.0))
            }
            PaintValue::ContextFill => state.context.as_ref().and_then(|c| c.fill.clone()),
            PaintValue::ContextStroke => state.context.as_ref().and_then(|c| c.stroke.clone()),
            PaintValue::Url(id, fallback) => {
                let target = self.doc.ids.get(id.as_str()).copied();
                match target.and_then(|t| self.paint_server(t, state)) {
                    Some(PaintServer::Paint(p)) => Some((p, 1.0)),
                    Some(PaintServer::None) if fallback.is_none() => None,
                    _ => fallback
                        .as_ref()
                        .and_then(|f| self.resolve_paint(node, f, state)),
                }
            }
        }
    }

    /// The `color` property of `node`.
    pub fn current_color(&self, node: NodeId) -> Color {
        let mut current = self.doc.find(node, "color");
        while let Some((at, v)) = current {
            if v.eq_ignore_ascii_case("currentcolor") {
                current = self.doc.parent(at).and_then(|p| self.doc.find(p, "color"));
                continue;
            }
            return match values::parse_color(v) {
                Some(ColorValue::Color(c)) => c,
                _ => Color::BLACK,
            };
        }
        Color::BLACK
    }

    /// Build a path node for `node` from geometry in user units.
    pub fn path_node(&mut self, node: NodeId, state: &State, data: Path) -> Option<PathNode> {
        if data.is_empty() {
            return None;
        }
        let fill = self.resolve_fill(node, state);
        let mut stroke = self.resolve_stroke(node, state);
        if let Some(s) = &mut stroke
            && !s.dasharray.is_empty()
            && let Some(len) = self
                .doc
                .attr(node, "pathLength")
                .and_then(values::parse_number)
            && len > 0.0
        {
            let actual: f32 = data
                .flatten_subpaths(0.01)
                .iter()
                .map(|(poly, closed)| {
                    let mut l: f32 = poly
                        .windows(2)
                        .map(|w| libm::hypotf(w[1].x - w[0].x, w[1].y - w[0].y))
                        .sum();
                    if *closed && let (Some(a), Some(b)) = (poly.first(), poly.last()) {
                        l += libm::hypotf(a.x - b.x, a.y - b.y);
                    }
                    l
                })
                .sum();
            let k = actual / len;
            for d in &mut s.dasharray {
                *d *= k;
            }
            s.dashoffset *= k;
        }
        let visible = !matches!(
            self.doc.prop(node, "visibility"),
            Some("hidden" | "collapse")
        );
        let paint_order = paint_order(self.doc.prop(node, "paint-order")).0;
        let anti_alias = !matches!(
            self.doc.prop(node, "shape-rendering"),
            Some("crispEdges" | "optimizeSpeed")
        );
        let bbox = path_bbox(&data);
        Some(PathNode {
            id: self.doc.attr(node, "id").unwrap_or("").to_owned(),
            visible,
            fill,
            stroke,
            paint_order,
            anti_alias,
            data,
            bbox,
            paint_bbox: None,
        })
    }
}

/// A resolved paint server reference.
pub enum PaintServer {
    Paint(Paint),
    /// A valid server that paints nothing (no stops, empty pattern).
    None,
}

/// `paint-order` as the full order of `fill`, `stroke` and `markers`.
pub fn paint_order_list(v: Option<&str>) -> [&'static str; 3] {
    let default = ["fill", "stroke", "markers"];
    let Some(v) = v else { return default };
    let mut order: Vec<&'static str> = Vec::new();
    for w in v.split_ascii_whitespace() {
        let Some(name) = default.iter().find(|d| **d == w) else {
            return default;
        };
        if order.contains(name) {
            return default;
        }
        order.push(name);
    }
    for d in default {
        if !order.contains(&d) {
            order.push(d);
        }
    }
    [order[0], order[1], order[2]]
}

/// `paint-order`: (fill/stroke order, markers first).
pub fn paint_order(v: Option<&str>) -> (PaintOrder, bool) {
    let Some(v) = v else {
        return (PaintOrder::FillAndStroke, false);
    };
    let words: Vec<&str> = v.split_ascii_whitespace().collect();
    if words.is_empty() || words == ["normal"] {
        return (PaintOrder::FillAndStroke, false);
    }
    let mut order: Vec<&str> = Vec::new();
    for w in &words {
        if matches!(*w, "fill" | "stroke" | "markers") && !order.contains(w) {
            order.push(w);
        } else {
            return (PaintOrder::FillAndStroke, false);
        }
    }
    for w in ["fill", "stroke", "markers"] {
        if !order.contains(&w) {
            order.push(w);
        }
    }
    let pos = |n: &str| order.iter().position(|w| *w == n).unwrap_or(0);
    let po = if pos("stroke") < pos("fill") {
        PaintOrder::StrokeAndFill
    } else {
        PaintOrder::FillAndStroke
    };
    (
        po,
        pos("markers") < pos("fill") && pos("markers") < pos("stroke"),
    )
}

pub fn parse_fill_rule(v: Option<&str>) -> FillRule {
    if v == Some("evenodd") {
        FillRule::EvenOdd
    } else {
        FillRule::NonZero
    }
}

/// An opacity number or percentage, clamped to 0..=1.
pub fn parse_opacity(v: &str) -> Option<f32> {
    let l = parse_length(v)?;
    let n = match l.unit {
        Unit::None => l.n,
        Unit::Percent => l.n / 100.0,
        _ => return None,
    };
    Some(n.clamp(0.0, 1.0))
}

pub fn parse_blend_mode(v: &str) -> BlendMode {
    match v.trim() {
        "multiply" => BlendMode::Multiply,
        "screen" => BlendMode::Screen,
        "overlay" => BlendMode::Overlay,
        "darken" => BlendMode::Darken,
        "lighten" => BlendMode::Lighten,
        "color-dodge" => BlendMode::ColorDodge,
        "color-burn" => BlendMode::ColorBurn,
        "hard-light" => BlendMode::HardLight,
        "soft-light" => BlendMode::SoftLight,
        "difference" => BlendMode::Difference,
        "exclusion" => BlendMode::Exclusion,
        "hue" => BlendMode::Hue,
        "saturation" => BlendMode::Saturation,
        "color" => BlendMode::Color,
        "luminosity" => BlendMode::Luminosity,
        _ => BlendMode::Normal,
    }
}

pub fn is_invertible(ts: &Transform) -> bool {
    ts.m.iter().all(|v| v.is_finite()) && ts.invert().is_some()
}

/// The tight bounding box of a path (curves flattened finely).
pub fn path_bbox(path: &Path) -> Option<Rect> {
    let mut b: Option<[f32; 4]> = None;
    for (poly, _) in path.flatten_subpaths(0.01) {
        for p in poly {
            if !(p.x.is_finite() && p.y.is_finite()) {
                continue;
            }
            let r = b.get_or_insert([p.x, p.y, p.x, p.y]);
            r[0] = r[0].min(p.x);
            r[1] = r[1].min(p.y);
            r[2] = r[2].max(p.x);
            r[3] = r[3].max(p.y);
        }
    }
    // Single points (a lone move-to) have no polyline.
    if b.is_none() {
        for c in &path.commands {
            if let bmux_raster::path::PathCommand::MoveTo(p) = c {
                b = Some([p.x, p.y, p.x, p.y]);
            }
        }
    }
    b.map(|[x0, y0, x1, y1]| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

/// A black, filled rectangle (for viewport clips).
pub fn rect_path_node(rect: Rect) -> Node {
    let data = rect.to_path();
    Node::Path(Box::new(PathNode {
        id: String::new(),
        visible: true,
        fill: Some(Fill {
            paint: Paint::Color(Color::BLACK),
            opacity: 1.0,
            rule: FillRule::NonZero,
        }),
        stroke: None,
        paint_order: PaintOrder::FillAndStroke,
        anti_alias: true,
        bbox: Some(rect),
        paint_bbox: None,
        data,
    }))
}
