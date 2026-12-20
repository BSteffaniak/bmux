//! Clip paths, masks and filters.

use std::sync::Arc;

use bmux_raster::path::Transform;

use crate::doc::NodeId;
use crate::tree::{
    ClipPath, ColorMatrixKind, ColorSpace, CompositeOperator, Filter, Group, Image, ImageRendering,
    Input, Mask, MaskType, MorphologyOperator, Primitive, PrimitiveKind, Rect, TransferFunction,
    Units,
};
use crate::values::{
    self, Color, ColorValue, Length, Unit, parse_angle, parse_aspect, parse_color, parse_length,
    parse_number, parse_number_list,
};

use super::{Axis, Converter, State, parse_blend_mode, parse_opacity};

impl Converter<'_> {
    /// The clip path `node` names, or `None` when it is invalid (the referencing element is
    /// then not rendered).
    pub fn convert_clip_path(&mut self, node: NodeId, state: &State) -> Option<Arc<ClipPath>> {
        if !self.doc.is(node, "clipPath") {
            return None;
        }
        if let Some(c) = self.clips.get(&node) {
            return c.clone();
        }
        if self.active.contains(&node) {
            return None;
        }
        self.active.insert(node);
        let result = self.build_clip_path(node, state);
        self.active.remove(&node);
        self.clips.insert(node, result.clone());
        result
    }

    fn build_clip_path(&mut self, node: NodeId, state: &State) -> Option<Arc<ClipPath>> {
        let units = match self.doc.attr(node, "clipPathUnits").map(str::trim) {
            Some("objectBoundingBox") => Units::ObjectBoundingBox,
            _ => Units::UserSpaceOnUse,
        };
        let transform = self
            .doc
            .attr(node, "transform")
            .and_then(values::parse_transform)
            .unwrap_or(Transform::IDENTITY);
        // These transforms act in the referencing element's user space: the origin is
        // relative to the viewport (transform-box: view-box).
        let reference = Rect::new(0.0, 0.0, state.view_box.w, state.view_box.h);
        let transform = self.apply_origin(node, transform, reference, state, Units::UserSpaceOnUse);
        if !super::is_invertible(&transform) {
            return None;
        }
        let clip_path = match self.effect_ref(node, "clip-path", "clipPath") {
            Some(t) => Some(self.convert_clip_path(t, state)?),
            None => None,
        };
        let mut inner = state.clone();
        inner.in_clip = true;
        inner.context = None;
        inner.depth += 1;
        let mut children = Vec::new();
        self.convert_children(node, &inner, &mut children);
        Some(Arc::new(ClipPath {
            id: self.doc.attr(node, "id").unwrap_or("").to_owned(),
            units,
            transform,
            clip_path,
            root: Group {
                children,
                ..Group::default()
            },
        }))
    }

    /// The mask `node` names, or `None` when it is invalid.
    pub fn convert_mask(&mut self, node: NodeId, state: &State) -> Option<Arc<Mask>> {
        if !self.doc.is(node, "mask") {
            return None;
        }
        if let Some(m) = self.masks.get(&node) {
            return m.clone();
        }
        if self.active.contains(&node) {
            return None;
        }
        self.active.insert(node);
        let result = self.build_mask(node, state);
        self.active.remove(&node);
        self.masks.insert(node, result.clone());
        result
    }

    fn region(&mut self, node: NodeId, units: Units, state: &State) -> Rect {
        let pct = |v: f32| Length::new(v, Unit::Percent);
        let get = |c: &mut Self, name: &str, axis: Axis, default: Length| {
            let l = c
                .doc
                .attr(node, name)
                .and_then(parse_length)
                .unwrap_or(default);
            c.user_length(node, l, axis, state, units)
        };
        Rect::new(
            get(self, "x", Axis::X, pct(-10.0)),
            get(self, "y", Axis::Y, pct(-10.0)),
            get(self, "width", Axis::X, pct(120.0)),
            get(self, "height", Axis::Y, pct(120.0)),
        )
    }

    /// Whether following `mask` references from `start` leads back to `target`.
    fn mask_chain_reaches(&self, start: NodeId, target: NodeId) -> bool {
        let mut seen = vec![start];
        let mut current = start;
        while let Some(next) = self
            .doc
            .attr(current, "mask")
            .and_then(|v| self.doc.resolve_ref(v))
        {
            if next == target {
                return true;
            }
            if seen.contains(&next) || seen.len() > 64 {
                return false;
            }
            seen.push(next);
            current = next;
        }
        false
    }

    fn build_mask(&mut self, node: NodeId, state: &State) -> Option<Arc<Mask>> {
        let units = match self.doc.attr(node, "maskUnits").map(str::trim) {
            Some("userSpaceOnUse") => Units::UserSpaceOnUse,
            _ => Units::ObjectBoundingBox,
        };
        let content_units = match self.doc.attr(node, "maskContentUnits").map(str::trim) {
            Some("objectBoundingBox") => Units::ObjectBoundingBox,
            _ => Units::UserSpaceOnUse,
        };
        let rect = self.region(node, units, state);
        if !rect.is_valid() {
            return None;
        }
        let kind = match self.doc.attr(node, "mask-type").map(str::trim) {
            Some("alpha") => MaskType::Alpha,
            _ => MaskType::Luminance,
        };
        let color_space = if self.doc.prop(node, "color-interpolation") == Some("linearRGB") {
            ColorSpace::LinearRgb
        } else {
            ColorSpace::Srgb
        };
        let mask = match self.effect_ref(node, "mask", "mask") {
            Some(t) if !self.mask_chain_reaches(t, node) => {
                let m = self.convert_mask(t, state)?;
                Some(self.apply_mask_mode(node, m))
            }
            _ => None,
        };
        let mut inner = state.clone();
        inner.context = None;
        inner.in_clip = false;
        inner.depth += 1;
        let mut children = Vec::new();
        self.convert_children(node, &inner, &mut children);
        Some(Arc::new(Mask {
            id: self.doc.attr(node, "id").unwrap_or("").to_owned(),
            units,
            content_units,
            rect,
            kind,
            color_space,
            mask,
            root: Group {
                children,
                ..Group::default()
            },
        }))
    }

    /// The filters of a `filter` property value. `None` means the element must not be
    /// rendered (an invalid reference).
    pub fn convert_filters(
        &mut self,
        node: NodeId,
        value: &str,
        state: &State,
    ) -> Option<Vec<Arc<Filter>>> {
        // An unresolvable reference or an invalid function voids the whole list (the
        // element renders unfiltered); an invalid referenced filter hides the element.
        let mut out = Vec::new();
        for item in split_functions(value) {
            if item.starts_with("url(") {
                let Some(target) = self
                    .doc
                    .resolve_ref(&item)
                    .filter(|&t| self.doc.is(t, "filter"))
                else {
                    return Some(Vec::new());
                };
                out.push(self.convert_filter_element(target, state)?);
            } else {
                let Some(f) = self.filter_function(node, &item, state) else {
                    return Some(Vec::new());
                };
                out.push(Arc::new(f));
            }
        }
        Some(out)
    }

    fn convert_filter_element(&mut self, node: NodeId, state: &State) -> Option<Arc<Filter>> {
        if !self.doc.is(node, "filter") {
            return None;
        }
        if let Some(f) = self.filters.get(&node) {
            return f.clone();
        }
        if self.active.contains(&node) {
            return None;
        }
        self.active.insert(node);
        let result = self.build_filter(node, state).map(Arc::new);
        self.active.remove(&node);
        self.filters.insert(node, result.clone());
        result
    }

    #[allow(clippy::too_many_lines)] // One arm per primitive.
    fn build_filter(&mut self, node: NodeId, state: &State) -> Option<Filter> {
        let chain: Vec<NodeId> = self
            .href_chain(node)
            .into_iter()
            .filter(|&n| self.doc.is(n, "filter"))
            .collect();
        let attr_node = |c: &Self, name: &str| {
            chain
                .iter()
                .copied()
                .find(|&n| c.doc.attr(n, name).is_some())
        };
        let units =
            match attr_node(self, "filterUnits").and_then(|n| self.doc.attr(n, "filterUnits")) {
                Some("userSpaceOnUse") => Units::UserSpaceOnUse,
                _ => Units::ObjectBoundingBox,
            };
        let primitive_units = match attr_node(self, "primitiveUnits")
            .and_then(|n| self.doc.attr(n, "primitiveUnits"))
        {
            Some("objectBoundingBox") => Units::ObjectBoundingBox,
            _ => Units::UserSpaceOnUse,
        };
        let pct = |v: f32| Length::new(v, Unit::Percent);
        let region = |c: &mut Self, name: &str, axis: Axis, default: Length| {
            let (n, l) = attr_node(c, name)
                .and_then(|n| c.doc.attr(n, name).and_then(parse_length).map(|l| (n, l)))
                .unwrap_or((node, default));
            c.user_length(n, l, axis, state, units)
        };
        let rect = Rect::new(
            region(self, "x", Axis::X, pct(-10.0)),
            region(self, "y", Axis::Y, pct(-10.0)),
            region(self, "width", Axis::X, pct(120.0)),
            region(self, "height", Axis::Y, pct(120.0)),
        );
        if !rect.is_valid() {
            return None;
        }
        let source = chain
            .iter()
            .copied()
            .find(|&n| self.doc.element_children(n).next().is_some())
            .unwrap_or(node);
        let mut primitives = Vec::new();
        let mut results: Vec<String> = Vec::new();
        let children: Vec<NodeId> = self.doc.element_children(source).collect();
        for fe in children {
            let Some(tag) = self.doc.tag(fe).map(str::to_owned) else {
                continue;
            };
            if !tag.starts_with("fe") {
                continue;
            }
            let input = |c: &Self, name: &str| parse_input(c.doc.attr(fe, name), &results);
            let in1 = input(self, "in");
            let num = |c: &Self, name: &str, d: f32| {
                c.doc.attr(fe, name).and_then(parse_number).unwrap_or(d)
            };
            let kind = match tag.as_str() {
                "feGaussianBlur" => {
                    let (sx, sy) = std_dev(self.doc.attr(fe, "stdDeviation"), 0.0);
                    PrimitiveKind::GaussianBlur {
                        input: in1,
                        std_dev_x: sx,
                        std_dev_y: sy,
                    }
                }
                "feOffset" => PrimitiveKind::Offset {
                    input: in1,
                    dx: num(self, "dx", 0.0),
                    dy: num(self, "dy", 0.0),
                },
                "feFlood" => PrimitiveKind::Flood {
                    color: self.flood_color(fe),
                },
                "feComposite" => {
                    let operator = match self.doc.attr(fe, "operator").map(str::trim) {
                        Some("in") => CompositeOperator::In,
                        Some("out") => CompositeOperator::Out,
                        Some("atop") => CompositeOperator::Atop,
                        Some("xor") => CompositeOperator::Xor,
                        Some("arithmetic") => CompositeOperator::Arithmetic(
                            num(self, "k1", 0.0),
                            num(self, "k2", 0.0),
                            num(self, "k3", 0.0),
                            num(self, "k4", 0.0),
                        ),
                        _ => CompositeOperator::Over,
                    };
                    PrimitiveKind::Composite {
                        input1: in1,
                        input2: input(self, "in2"),
                        operator,
                    }
                }
                "feMerge" => {
                    let inputs = self
                        .doc
                        .element_children(fe)
                        .filter(|&n| self.doc.is(n, "feMergeNode"))
                        .map(|n| parse_input(self.doc.attr(n, "in"), &results))
                        .collect();
                    PrimitiveKind::Merge { inputs }
                }
                "feColorMatrix" => {
                    let values = self.doc.attr(fe, "values");
                    let kind = match self.doc.attr(fe, "type").map(str::trim) {
                        Some("saturate") => ColorMatrixKind::Saturate(
                            values.and_then(parse_number).map_or(1.0, |v| v.max(0.0)),
                        ),
                        Some("hueRotate") => {
                            ColorMatrixKind::HueRotate(values.and_then(parse_number).unwrap_or(0.0))
                        }
                        Some("luminanceToAlpha") => ColorMatrixKind::LuminanceToAlpha,
                        _ => {
                            let v = values.map(parse_number_list).unwrap_or_default();
                            if v.len() == 20 {
                                ColorMatrixKind::Matrix(v)
                            } else {
                                ColorMatrixKind::Matrix(identity_matrix())
                            }
                        }
                    };
                    PrimitiveKind::ColorMatrix { input: in1, kind }
                }
                "feBlend" => PrimitiveKind::Blend {
                    input1: in1,
                    input2: input(self, "in2"),
                    mode: parse_blend_mode(self.doc.attr(fe, "mode").unwrap_or("normal")),
                },
                "feDropShadow" => {
                    let (sx, sy) = std_dev(self.doc.attr(fe, "stdDeviation"), 2.0);
                    PrimitiveKind::DropShadow {
                        input: in1,
                        dx: num(self, "dx", 2.0),
                        dy: num(self, "dy", 2.0),
                        std_dev_x: sx,
                        std_dev_y: sy,
                        color: self.flood_color(fe),
                    }
                }
                "feComponentTransfer" => {
                    let mut functions: [TransferFunction; 4] = Default::default();
                    for f in self.doc.element_children(fe) {
                        let index = match self.doc.tag(f) {
                            Some("feFuncR") => 0,
                            Some("feFuncG") => 1,
                            Some("feFuncB") => 2,
                            Some("feFuncA") => 3,
                            _ => continue,
                        };
                        functions[index] = self.transfer_function(f);
                    }
                    PrimitiveKind::ComponentTransfer {
                        input: in1,
                        functions,
                    }
                }
                "feMorphology" => {
                    let operator = if self.doc.attr(fe, "operator").map(str::trim) == Some("dilate")
                    {
                        MorphologyOperator::Dilate
                    } else {
                        MorphologyOperator::Erode
                    };
                    let (rx, ry) = std_dev(self.doc.attr(fe, "radius"), 0.0);
                    PrimitiveKind::Morphology {
                        input: in1,
                        operator,
                        radius_x: rx,
                        radius_y: ry,
                    }
                }
                "feTile" => PrimitiveKind::Tile { input: in1 },
                "feImage" => self.fe_image(fe, state),
                _ => PrimitiveKind::Unsupported,
            };
            let sub = |c: &mut Self, name: &str, axis: Axis| -> Option<f32> {
                let l = c.doc.attr(fe, name).and_then(parse_length)?;
                Some(c.user_length(fe, l, axis, state, primitive_units))
            };
            let x = sub(self, "x", Axis::X);
            let y = sub(self, "y", Axis::Y);
            let width = sub(self, "width", Axis::X);
            let height = sub(self, "height", Axis::Y);
            if width.is_some_and(|w| w <= 0.0) || height.is_some_and(|h| h <= 0.0) {
                // An invalid subregion disables the whole filter.
                return None;
            }
            let color_space = match self.doc.prop(fe, "color-interpolation-filters") {
                Some("sRGB") => ColorSpace::Srgb,
                _ => ColorSpace::LinearRgb,
            };
            let result = self.doc.attr(fe, "result").unwrap_or("").trim().to_owned();
            if !result.is_empty() {
                results.push(result.clone());
            }
            primitives.push(Primitive {
                x,
                y,
                width,
                height,
                color_space,
                result,
                kind,
            });
        }
        Some(Filter {
            id: self.doc.attr(node, "id").unwrap_or("").to_owned(),
            units,
            primitive_units,
            rect,
            primitives,
        })
    }

    fn flood_color(&self, fe: NodeId) -> Color {
        let color = match self.doc.attr(fe, "flood-color").map(parse_color) {
            Some(Some(ColorValue::Color(c))) => c,
            Some(Some(ColorValue::CurrentColor)) => self.current_color(fe),
            _ => Color::BLACK,
        };
        let opacity = self
            .doc
            .attr(fe, "flood-opacity")
            .and_then(parse_opacity)
            .unwrap_or(1.0);
        Color {
            a: color.a * opacity,
            ..color
        }
    }

    fn transfer_function(&self, f: NodeId) -> TransferFunction {
        let num = |name: &str, d: f32| self.doc.attr(f, name).and_then(parse_number).unwrap_or(d);
        let table = || {
            self.doc
                .attr(f, "tableValues")
                .map(parse_number_list)
                .unwrap_or_default()
        };
        match self.doc.attr(f, "type").map(str::trim) {
            Some("table") => {
                let t = table();
                if t.is_empty() {
                    TransferFunction::Identity
                } else {
                    TransferFunction::Table(t)
                }
            }
            Some("discrete") => {
                let t = table();
                if t.is_empty() {
                    TransferFunction::Identity
                } else {
                    TransferFunction::Discrete(t)
                }
            }
            Some("linear") => TransferFunction::Linear(num("slope", 1.0), num("intercept", 0.0)),
            Some("gamma") => TransferFunction::Gamma(
                num("amplitude", 1.0),
                num("exponent", 1.0),
                num("offset", 0.0),
            ),
            _ => TransferFunction::Identity,
        }
    }

    fn fe_image(&mut self, fe: NodeId, state: &State) -> PrimitiveKind {
        let Some(href) = self.doc.attr(fe, "href").map(str::trim).map(str::to_owned) else {
            return PrimitiveKind::Unsupported;
        };
        if let Some(id) = href.strip_prefix('#') {
            let Some(&target) = self.doc.ids.get(id) else {
                return PrimitiveKind::Unsupported;
            };
            if self.active.contains(&target) {
                return PrimitiveKind::Unsupported;
            }
            self.active.insert(target);
            let mut inner = state.clone();
            inner.depth += 1;
            let mut children = Vec::new();
            // The referenced element renders as if `use`d, ignoring its `display` parent
            // context (it may live in <defs>).
            self.convert_element(target, &inner, &mut children);
            self.active.remove(&target);
            return PrimitiveKind::ImageElement {
                root: Group {
                    children,
                    ..Group::default()
                },
            };
        }
        let Some(kind) = self.load_image(&href) else {
            return PrimitiveKind::Unsupported;
        };
        let aspect = parse_aspect(self.doc.attr(fe, "preserveAspectRatio").unwrap_or(""));
        let rendering = match self.doc.prop(fe, "image-rendering") {
            Some("optimizeSpeed" | "pixelated" | "crisp-edges") => ImageRendering::Pixelated,
            _ => ImageRendering::Smooth,
        };
        let _ = state;
        PrimitiveKind::Image {
            image: Box::new(Image {
                id: String::new(),
                visible: true,
                view_rect: Rect::new(0.0, 0.0, 1.0, 1.0),
                aspect,
                rendering,
                kind,
            }),
        }
    }

    /// A CSS filter function as a one-primitive filter over the bounding box.
    #[allow(clippy::too_many_lines)] // One linear pipeline; splitting it obscures the data flow.
    fn filter_function(&mut self, node: NodeId, item: &str, state: &State) -> Option<Filter> {
        let open = item.find('(')?;
        let name = item[..open].trim().to_ascii_lowercase();
        let args = item[open + 1..].trim_end().strip_suffix(')')?.trim();
        let amount = |default: f32| -> Option<f32> {
            if args.is_empty() {
                return Some(default);
            }
            let l = parse_length(args)?;
            let v = match l.unit {
                Unit::None => l.n,
                Unit::Percent => l.n / 100.0,
                _ => return None,
            };
            // Negative amounts are invalid.
            (v >= 0.0).then_some(v)
        };
        let input = Input::SourceGraphic;
        let matrix = |m: Vec<f32>| PrimitiveKind::ColorMatrix {
            input: Input::SourceGraphic,
            kind: ColorMatrixKind::Matrix(m),
        };
        let kind = match name.as_str() {
            "blur" => {
                let s = if args.is_empty() {
                    0.0
                } else {
                    let l = parse_length(args)?;
                    if l.unit == Unit::Percent {
                        return None;
                    }
                    self.user_length(node, l, Axis::X, state, Units::UserSpaceOnUse)
                };
                if s < 0.0 {
                    return None;
                }
                PrimitiveKind::GaussianBlur {
                    input,
                    std_dev_x: s,
                    std_dev_y: s,
                }
            }
            "drop-shadow" => self.drop_shadow_function(node, args, state)?,
            "grayscale" => {
                let a = 1.0 - amount(1.0)?.clamp(0.0, 1.0);
                PrimitiveKind::ColorMatrix {
                    input,
                    kind: ColorMatrixKind::Saturate(a),
                }
            }
            "saturate" => PrimitiveKind::ColorMatrix {
                input,
                kind: ColorMatrixKind::Saturate(amount(1.0)?.max(0.0)),
            },
            "hue-rotate" => PrimitiveKind::ColorMatrix {
                input,
                kind: ColorMatrixKind::HueRotate(if args.is_empty() || args == "0" {
                    0.0
                } else if args.ends_with(|c: char| c.is_ascii_digit() || c == '.') {
                    // An angle needs a unit.
                    return None;
                } else {
                    parse_angle(args)?
                }),
            },
            "sepia" => {
                let a = 1.0 - amount(1.0)?.clamp(0.0, 1.0);
                matrix(vec![
                    0.607f32.mul_add(a, 0.393),
                    0.769f32.mul_add(-a, 0.769),
                    0.189f32.mul_add(-a, 0.189),
                    0.0,
                    0.0,
                    0.349f32.mul_add(-a, 0.349),
                    0.314f32.mul_add(a, 0.686),
                    0.168f32.mul_add(-a, 0.168),
                    0.0,
                    0.0,
                    0.272f32.mul_add(-a, 0.272),
                    0.534f32.mul_add(-a, 0.534),
                    0.869f32.mul_add(a, 0.131),
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    1.0,
                    0.0,
                ])
            }
            "invert" => {
                let a = amount(1.0)?.clamp(0.0, 1.0);
                let f = TransferFunction::Table(vec![a, 1.0 - a]);
                PrimitiveKind::ComponentTransfer {
                    input,
                    functions: [f.clone(), f.clone(), f, TransferFunction::Identity],
                }
            }
            "opacity" => {
                let a = amount(1.0)?.clamp(0.0, 1.0);
                PrimitiveKind::ComponentTransfer {
                    input,
                    functions: [
                        TransferFunction::Identity,
                        TransferFunction::Identity,
                        TransferFunction::Identity,
                        TransferFunction::Table(vec![0.0, a]),
                    ],
                }
            }
            "brightness" => {
                let a = amount(1.0)?.max(0.0);
                let f = TransferFunction::Linear(a, 0.0);
                PrimitiveKind::ComponentTransfer {
                    input,
                    functions: [f.clone(), f.clone(), f, TransferFunction::Identity],
                }
            }
            "contrast" => {
                let a = amount(1.0)?.max(0.0);
                let f = TransferFunction::Linear(a, (1.0 - a) / 2.0);
                PrimitiveKind::ComponentTransfer {
                    input,
                    functions: [f.clone(), f.clone(), f, TransferFunction::Identity],
                }
            }
            _ => return None,
        };
        Some(Filter {
            id: String::new(),
            units: Units::ObjectBoundingBox,
            primitive_units: Units::UserSpaceOnUse,
            rect: Rect::new(-1.0, -1.0, 3.0, 3.0),
            primitives: vec![Primitive {
                x: None,
                y: None,
                width: None,
                height: None,
                color_space: ColorSpace::Srgb,
                result: String::new(),
                kind,
            }],
        })
    }

    fn drop_shadow_function(
        &mut self,
        node: NodeId,
        args: &str,
        state: &State,
    ) -> Option<PrimitiveKind> {
        let mut lengths = Vec::new();
        let mut color = None;
        for part in split_functions(args) {
            if let Some(l) = parse_length(&part) {
                lengths.push(self.user_length(node, l, Axis::X, state, Units::UserSpaceOnUse));
            } else {
                color = Some(match parse_color(&part)? {
                    ColorValue::Color(c) => c,
                    ColorValue::CurrentColor => self.current_color(node),
                });
            }
        }
        let (dx, dy, blur) = match lengths.as_slice() {
            [dx, dy] => (*dx, *dy, 0.0),
            [dx, dy, b] => (*dx, *dy, *b),
            _ => return None,
        };
        Some(PrimitiveKind::DropShadow {
            input: Input::SourceGraphic,
            dx,
            dy,
            std_dev_x: blur,
            std_dev_y: blur,
            color: color.unwrap_or_else(|| self.current_color(node)),
        })
    }
}

fn identity_matrix() -> Vec<f32> {
    let mut m = vec![0.0; 20];
    for i in 0..4 {
        m[i * 6] = 1.0;
    }
    m
}

/// `stdDeviation` / `radius`: one or two numbers (negative values are clamped to zero,
/// which disables the effect).
fn std_dev(v: Option<&str>, default: f32) -> (f32, f32) {
    let n = v.map(parse_number_list).unwrap_or_default();
    match n.as_slice() {
        [a] => (a.max(0.0), a.max(0.0)),
        [a, b] => {
            if *a < 0.0 || *b < 0.0 {
                (0.0, 0.0)
            } else {
                (*a, *b)
            }
        }
        _ => (default, default),
    }
}

fn parse_input(v: Option<&str>, results: &[String]) -> Input {
    match v.map(str::trim) {
        Some("SourceGraphic") => Input::SourceGraphic,
        Some("SourceAlpha") => Input::SourceAlpha,
        Some("BackgroundImage" | "BackgroundAlpha" | "FillPaint" | "StrokePaint") => {
            Input::Reference("\u{0}transparent".to_owned())
        }
        Some(name) if results.iter().any(|r| r == name) => Input::Reference(name.to_owned()),
        _ => Input::Reference(String::new()),
    }
}

/// Split a value into whitespace-separated items, keeping parenthesized groups whole.
fn split_functions(v: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    for c in v.chars() {
        match c {
            '(' => {
                depth += 1;
                current.push(c);
            }
            ')' => {
                depth -= 1;
                current.push(c);
                if depth == 0 {
                    out.push(std::mem::take(&mut current).trim().to_owned());
                }
            }
            c if c.is_whitespace() && depth == 0 => {
                if !current.trim().is_empty() {
                    out.push(std::mem::take(&mut current).trim().to_owned());
                }
                current.clear();
            }
            _ => current.push(c),
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_owned());
    }
    out
}
