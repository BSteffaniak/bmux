//! The `filter` attribute (CSS filter function lists) and the Gaussian blur shared with
//! shadows.

use bmux_css::syntax::{ComponentValue, Cursor, Token, parse_component_values, preprocess};
use bmux_css::values::color::{Color as CssColor, ColorContext};
use bmux_css::values::units::{Unit, UnitCategory};

use bmux_raster::path::blur::{Kernel, blur_columns, blur_rows};

use crate::color::Rgba;
use crate::composite::Layer;
use crate::paint::to_premultiplied;

/// One filter function.
#[derive(Debug, Clone, PartialEq)]
pub enum FilterOp {
    /// `blur(<length>)`: a Gaussian blur with this standard deviation in px.
    Blur(f64),
    /// `drop-shadow(<color>? <dx> <dy> <blur>?)`.
    DropShadow {
        /// Horizontal offset in px.
        dx: f64,
        /// Vertical offset in px.
        dy: f64,
        /// Standard deviation in px.
        blur: f64,
        /// Shadow colour.
        color: Rgba,
    },
    /// `brightness(<number>)`.
    Brightness(f64),
    /// `contrast(<number>)`.
    Contrast(f64),
    /// `grayscale(<number>)`.
    Grayscale(f64),
    /// `hue-rotate(<angle>)`, in degrees.
    HueRotate(f64),
    /// `invert(<number>)`.
    Invert(f64),
    /// `opacity(<number>)`.
    Opacity(f64),
    /// `saturate(<number>)`.
    Saturate(f64),
    /// `sepia(<number>)`.
    Sepia(f64),
    /// `url(...)`: SVG filter references, which canvases outside documents cannot resolve
    /// (drawn unfiltered).
    Url(String),
}

fn length(value: &ComponentValue, font_px: f64) -> Option<f64> {
    match value {
        ComponentValue::Token(Token::Number(n), _) if n.value == 0.0 => Some(0.0),
        ComponentValue::Token(Token::Dimension { number, unit }, _) => {
            let unit = Unit::from_name(unit)?;
            if unit.category() != UnitCategory::Length {
                return None;
            }
            unit.to_canonical(number.value).or_else(|| match unit {
                Unit::Em | Unit::Rem => Some(number.value * font_px),
                Unit::Ex | Unit::Ch => Some(number.value * font_px / 2.0),
                _ => None,
            })
        }
        _ => None,
    }
}

fn amount(value: &ComponentValue) -> Option<f64> {
    match value {
        ComponentValue::Token(Token::Number(n), _) => Some(n.value),
        ComponentValue::Token(Token::Percentage(n), _) => Some(n.value / 100.0),
        _ => None,
    }
}

fn angle(value: &ComponentValue) -> Option<f64> {
    match value {
        ComponentValue::Token(Token::Number(n), _) if n.value == 0.0 => Some(0.0),
        ComponentValue::Token(Token::Dimension { number, unit }, _) => {
            let unit = Unit::from_name(unit)?;
            if unit.category() != UnitCategory::Angle {
                return None;
            }
            unit.to_canonical(number.value)
        }
        _ => None,
    }
}

fn arguments(values: &[ComponentValue]) -> Vec<&ComponentValue> {
    values
        .iter()
        .filter(|v| !matches!(v, ComponentValue::Token(Token::Whitespace, _)))
        .collect()
}

fn parse_drop_shadow(values: &[ComponentValue], font_px: f64) -> Option<FilterOp> {
    let mut lengths = Vec::new();
    let mut color = None;
    let mut index = 0;
    let items = arguments(values);
    while index < items.len() {
        if let Some(l) = length(items[index], font_px) {
            if lengths.len() == 3 {
                return None;
            }
            lengths.push(l);
            index += 1;
            continue;
        }
        if color.is_some() {
            return None;
        }
        let slice = std::slice::from_ref(items[index]);
        let mut cursor = Cursor::new(slice);
        let parsed = CssColor::parse(&mut cursor).ok()?;
        let context = ColorContext {
            current_color: bmux_css::values::color::AbsoluteColor::black(),
            dark: false,
        };
        let [r, g, b, a] = parsed.resolve(&context).to_rgba8();
        color = Some(Rgba::new(r, g, b, a));
        index += 1;
    }
    if lengths.len() < 2 || lengths.get(2).is_some_and(|b| *b < 0.0) {
        return None;
    }
    Some(FilterOp::DropShadow {
        dx: lengths[0],
        dy: lengths[1],
        blur: lengths.get(2).copied().unwrap_or(0.0) / 2.0,
        color: color.unwrap_or(Rgba::BLACK),
    })
}

/// Parse a `filter` value; `Some(empty)` for `none`, `None` when it does not parse (the
/// assignment is then ignored). `font_px` resolves font-relative lengths.
#[must_use]
pub fn parse_filter(text: &str, font_px: f64) -> Option<Vec<FilterOp>> {
    let source = preprocess(text);
    let values = parse_component_values(&source);
    let items = arguments(&values);
    if let [ComponentValue::Token(Token::Ident(name), _)] = items.as_slice()
        && name.eq_ignore_ascii_case("none")
    {
        return Some(Vec::new());
    }
    if items.is_empty() {
        return None;
    }
    let mut ops = Vec::new();
    for item in items {
        let op = match item {
            ComponentValue::Token(Token::Url(url), _) => FilterOp::Url(url.clone()),
            ComponentValue::Function(function) => {
                let name = function.name.to_ascii_lowercase();
                if name == "url" {
                    ops.push(FilterOp::Url(String::new()));
                    continue;
                }
                if name == "drop-shadow" {
                    ops.push(parse_drop_shadow(&function.arguments, font_px)?);
                    continue;
                }
                let args = arguments(&function.arguments);
                if args.len() > 1 {
                    return None;
                }
                let arg = args.first().copied();
                match name.as_str() {
                    "blur" => {
                        let v = arg.map_or(Some(0.0), |a| length(a, font_px))?;
                        if v < 0.0 {
                            return None;
                        }
                        FilterOp::Blur(v)
                    }
                    "hue-rotate" => FilterOp::HueRotate(arg.map_or(Some(0.0), angle)?),
                    _ => {
                        let v = arg.map_or(Some(1.0), amount)?;
                        if v < 0.0 {
                            return None;
                        }
                        match name.as_str() {
                            "brightness" => FilterOp::Brightness(v),
                            "contrast" => FilterOp::Contrast(v),
                            "grayscale" => FilterOp::Grayscale(v.min(1.0)),
                            "invert" => FilterOp::Invert(v.min(1.0)),
                            "opacity" => FilterOp::Opacity(v.min(1.0)),
                            "saturate" => FilterOp::Saturate(v),
                            "sepia" => FilterOp::Sepia(v.min(1.0)),
                            _ => return None,
                        }
                    }
                }
            }
            _ => return None,
        };
        ops.push(op);
    }
    Some(ops)
}

/// How far (in px) a filter list can spread content beyond its input bounds.
#[must_use]
pub fn filter_margin(ops: &[FilterOp]) -> f64 {
    ops.iter()
        .map(|op| match op {
            FilterOp::Blur(s) => s * 3.0,
            FilterOp::DropShadow { dx, dy, blur, .. } => dx.abs().max(dy.abs()) + blur * 3.0,
            _ => 0.0,
        })
        .sum()
}

/// Apply a filter list to a layer.
#[must_use]
pub fn apply_filters(mut layer: Layer, ops: &[FilterOp]) -> Layer {
    for op in ops {
        layer = match op {
            #[allow(clippy::cast_possible_truncation)] // Blur radii are small.
            FilterOp::Blur(s) => gaussian_blur(&layer, *s as f32),
            FilterOp::DropShadow {
                dx,
                dy,
                blur,
                color,
            } => {
                #[allow(clippy::cast_possible_truncation)] // Offsets are bounded px.
                let shadow = shadow_layer(&layer, *color, (*dx, *dy), *blur as f32);
                over(&shadow, &layer)
            }
            FilterOp::Url(_) => layer,
            other => {
                color_filter(&mut layer, other);
                layer
            }
        };
    }
    layer
}

/// `src` composited over `dst` into a layer covering both.
fn over(dst: &Layer, src: &Layer) -> Layer {
    let left = dst.left.min(src.left);
    let top = dst.top.min(src.top);
    let right = (i64::from(dst.left) + i64::try_from(dst.width).unwrap_or(0))
        .max(i64::from(src.left) + i64::try_from(src.width).unwrap_or(0));
    let bottom = (i64::from(dst.top) + i64::try_from(dst.height).unwrap_or(0))
        .max(i64::from(src.top) + i64::try_from(src.height).unwrap_or(0));
    let width = usize::try_from(right - i64::from(left)).unwrap_or(0);
    let height = usize::try_from(bottom - i64::from(top)).unwrap_or(0);
    let mut out = Layer::new(left, top, width, height);
    if width == 0 {
        return out;
    }
    let column = |layer: &Layer| usize::try_from(i64::from(layer.left) - i64::from(left));
    let (dst_column, src_column) = (column(dst).unwrap_or(0), column(src).unwrap_or(0));
    for (y, row) in (i64::from(top)..).zip(out.data.chunks_exact_mut(width)) {
        let below = dst.row(y);
        row[dst_column..dst_column + below.len()].copy_from_slice(below);
        let above = src.row(y);
        over_row(&mut row[src_column..src_column + above.len()], above);
    }
    out
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Composite a row over another.
    fn over_row(dst: &mut [[f32; 4]], src: &[[f32; 4]]) {
        for (d, s) in dst.iter_mut().zip(src) {
            *d = std::array::from_fn(|k| d[k].mul_add(1.0 - s[3], s[k]));
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// A row of a shadow moved by a part of a pixel, from the source's row and the one above it:
    /// `color` by the alpha between the four pixels around.
    fn blend_shadow_row(
        row: &[[f32; 4]],
        above: &[[f32; 4]],
        part: (f32, f32),
        color: [f32; 4],
        out: &mut [[f32; 4]],
    ) {
        let alpha = |row: &[[f32; 4]], x: usize| row.get(x).map_or(0.0, |p| p[3]);
        for (x, out) in out.iter_mut().enumerate() {
            let before = x.wrapping_sub(1);
            let (a, b) = (alpha(row, x), alpha(row, before));
            let (c, d) = (alpha(above, x), alpha(above, before));
            let top = (d - c).mul_add(part.0, c);
            let bottom = (b - a).mul_add(part.0, a);
            let alpha = (top - bottom).mul_add(part.1, bottom);
            *out = color.map(|v| v * alpha);
        }
    }
}

/// The shadow of `layer`: its alpha painted with `color`, offset and blurred.
#[must_use]
pub fn shadow_layer(layer: &Layer, color: Rgba, offset: (f64, f64), sigma: f32) -> Layer {
    // Offsets are applied in whole and fractional pixels: whole pixels move the layer,
    // fractions resample bilinearly.
    let (fx, fy) = (offset.0.floor(), offset.1.floor());
    #[allow(clippy::cast_possible_truncation)] // Bounded px offsets.
    let (tx, ty) = ((offset.0 - fx) as f32, (offset.1 - fy) as f32);
    let fractional = tx > 0.0 || ty > 0.0;
    let extra = usize::from(fractional);
    let mut out = Layer::new(0, 0, layer.width + extra, layer.height + extra);
    #[allow(clippy::cast_possible_truncation)] // Bounded px offsets.
    {
        out.left = layer.left.saturating_add(fx as i32);
        out.top = layer.top.saturating_add(fy as i32);
    }
    let c = to_premultiplied(color);
    if out.width > 0 {
        let rows = out.data.chunks_exact_mut(out.width);
        for (y, row) in (i64::from(layer.top)..).zip(rows) {
            if fractional {
                blend_shadow_row(layer.row(y), layer.row(y - 1), (tx, ty), c, row);
            } else {
                for (out, p) in row.iter_mut().zip(layer.row(y)) {
                    *out = c.map(|v| v * p[3]);
                }
            }
        }
    }
    if sigma > 0.0 {
        gaussian_blur(&out, sigma)
    } else {
        out
    }
}

/// A Gaussian blur with standard deviation `sigma` px; the result grows by the blur extent.
#[must_use]
pub fn gaussian_blur(layer: &Layer, sigma: f32) -> Layer {
    let sigma = sigma.min(512.0);
    let Some(kernel) = Kernel::new(sigma) else {
        return layer.clone();
    };
    if layer.width == 0 || layer.height == 0 {
        return layer.clone();
    }
    // Positive and bounded.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pad = (sigma * 3.0).ceil() as usize + 2;
    let width = layer.width + 2 * pad;
    let height = layer.height + 2 * pad;
    let mut data = vec![[0.0f32; 4]; width * height];
    for y in 0..layer.height {
        let row = &layer.data[y * layer.width..(y + 1) * layer.width];
        data[(y + pad) * width + pad..(y + pad) * width + pad + layer.width].copy_from_slice(row);
    }
    blur_rows(&mut data, width, &kernel);
    blur_columns(&mut data, width, &kernel);
    let pad_i = i32::try_from(pad).unwrap_or(0);
    Layer {
        left: layer.left.saturating_sub(pad_i),
        top: layer.top.saturating_sub(pad_i),
        width,
        height,
        data,
    }
}

/// Apply a colour-matrix style filter to unpremultiplied colours.
#[allow(clippy::cast_possible_truncation)] // Filter amounts are small ratios.
fn color_filter(layer: &mut Layer, op: &FilterOp) {
    let matrix: Option<[f32; 9]> = match *op {
        FilterOp::Grayscale(a) => {
            let s = (1.0 - a) as f32;
            Some([
                0.2126f32.mul_add(1.0 - s, s),
                0.7152f32.mul_add(-s, 0.7152),
                0.0722f32.mul_add(-s, 0.0722),
                0.2126f32.mul_add(-s, 0.2126),
                0.7152f32.mul_add(1.0 - s, s),
                0.0722f32.mul_add(-s, 0.0722),
                0.2126f32.mul_add(-s, 0.2126),
                0.7152f32.mul_add(-s, 0.7152),
                0.0722f32.mul_add(1.0 - s, s),
            ])
        }
        FilterOp::Sepia(a) => {
            let s = (1.0 - a) as f32;
            Some([
                0.607f32.mul_add(s, 0.393),
                0.769f32.mul_add(-s, 0.769),
                0.189f32.mul_add(-s, 0.189),
                0.349f32.mul_add(-s, 0.349),
                0.314f32.mul_add(s, 0.686),
                0.168f32.mul_add(-s, 0.168),
                0.272f32.mul_add(-s, 0.272),
                0.534f32.mul_add(-s, 0.534),
                0.869f32.mul_add(s, 0.131),
            ])
        }
        FilterOp::Saturate(s) => {
            let s = s as f32;
            Some([
                0.787f32.mul_add(s, 0.213),
                0.715f32.mul_add(-s, 0.715),
                0.072f32.mul_add(-s, 0.072),
                0.213f32.mul_add(-s, 0.213),
                0.285f32.mul_add(s, 0.715),
                0.072f32.mul_add(-s, 0.072),
                0.213f32.mul_add(-s, 0.213),
                0.715f32.mul_add(-s, 0.715),
                0.928f32.mul_add(s, 0.072),
            ])
        }
        FilterOp::HueRotate(deg) => {
            let r = deg.to_radians();
            let (sin, cos) = (libm::sin(r) as f32, libm::cos(r) as f32);
            Some([
                f32::mul_add(sin, -0.213, f32::mul_add(cos, 0.787, 0.213)),
                f32::mul_add(sin, -0.715, f32::mul_add(cos, -0.715, 0.715)),
                f32::mul_add(sin, 0.928, f32::mul_add(cos, -0.072, 0.072)),
                f32::mul_add(sin, 0.143, f32::mul_add(cos, -0.213, 0.213)),
                f32::mul_add(sin, 0.140, f32::mul_add(cos, 0.285, 0.715)),
                f32::mul_add(sin, -0.283, f32::mul_add(cos, -0.072, 0.072)),
                f32::mul_add(sin, -0.787, f32::mul_add(cos, -0.213, 0.213)),
                f32::mul_add(sin, 0.715, f32::mul_add(cos, -0.715, 0.715)),
                f32::mul_add(sin, 0.072, f32::mul_add(cos, 0.928, 0.072)),
            ])
        }
        _ => None,
    };
    filter_colors(&mut layer.data, op, matrix);
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Apply the matrix, or else `op`, to every colour.
    #[allow(clippy::cast_possible_truncation)] // Filter amounts are small ratios.
    fn filter_colors(data: &mut [[f32; 4]], op: &FilterOp, matrix: Option<[f32; 9]>) {
    for p in data {
        let a = p[3];
        if a <= 0.0 {
            continue;
        }
        let mut c = [p[0] / a, p[1] / a, p[2] / a];
        let mut alpha = a;
        if let Some(m) = matrix {
            c = [
                m[0].mul_add(c[0], m[1].mul_add(c[1], m[2] * c[2])),
                m[3].mul_add(c[0], m[4].mul_add(c[1], m[5] * c[2])),
                m[6].mul_add(c[0], m[7].mul_add(c[1], m[8] * c[2])),
            ];
        } else {
            match *op {
                FilterOp::Brightness(v) => c = c.map(|x| x * v as f32),
                FilterOp::Contrast(v) => {
                    let v = v as f32;
                    c = c.map(|x| v.mul_add(x, 0.5f32.mul_add(-v, 0.5)));
                }
                FilterOp::Invert(v) => {
                    let v = v as f32;
                    c = c.map(|x| 2.0f32.mul_add(-v, 1.0).mul_add(x, v));
                }
                FilterOp::Opacity(v) => alpha *= v as f32,
                _ => {}
            }
        }
        let c = c.map(|x| x.clamp(0.0, 1.0));
        *p = [c[0] * alpha, c[1] * alpha, c[2] * alpha, alpha];
    }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_filter_lists() {
        assert_eq!(parse_filter("none", 10.0), Some(vec![]));
        assert_eq!(
            parse_filter("blur(2px)", 10.0),
            Some(vec![FilterOp::Blur(2.0)])
        );
        assert_eq!(parse_filter("blur(-2px)", 10.0), None);
        assert_eq!(
            parse_filter("grayscale(50%) opacity(2)", 10.0),
            Some(vec![FilterOp::Grayscale(0.5), FilterOp::Opacity(1.0)])
        );
        assert_eq!(
            parse_filter("drop-shadow(2px 3px 4px red)", 10.0),
            Some(vec![FilterOp::DropShadow {
                dx: 2.0,
                dy: 3.0,
                blur: 2.0,
                color: Rgba::new(255, 0, 0, 255)
            }])
        );
        assert_eq!(
            parse_filter("hue-rotate(90deg)", 10.0),
            Some(vec![FilterOp::HueRotate(90.0)])
        );
        assert_eq!(parse_filter("bogus(1)", 10.0), None);
        assert_eq!(parse_filter("", 10.0), None);
    }

    #[test]
    fn blur_preserves_total_alpha() {
        let mut layer = Layer::new(10, 10, 3, 3);
        layer.data[4] = [1.0, 0.0, 0.0, 1.0];
        for sigma in [0.5f32, 1.5, 3.0, 4.5] {
            let out = gaussian_blur(&layer, sigma);
            let total: f32 = out.data.iter().map(|p| p[3]).sum();
            assert!((total - 1.0).abs() < 1e-3, "{sigma}: {total}");
            assert!(out.left < 10);
        }
    }
}
