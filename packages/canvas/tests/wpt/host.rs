//! The canvas API bound into the test interpreter: `HTMLCanvasElement` / `OffscreenCanvas`,
//! `CanvasRenderingContext2D`, `Path2D`, `CanvasGradient`, `CanvasPattern`, `ImageData`,
//! `DOMMatrix`, `TextMetrics`, test images, and the `Math` / `document` globals the test
//! bodies use. WebIDL conversions follow the standard where tests observe them.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use bmux_canvas::{
    Canvas2d, CanvasError, CanvasGradient, CanvasPattern, Direction, FillRule, FontKerning, Image,
    ImageData, LineCap, LineJoin, Matrix, Path2D, Radius, SmoothingQuality, Style, TextAlign,
    TextBaseline, TextMetrics,
};

use crate::js::{Interp, Res, Value, throw, unsupported};

pub const GLOBALS: &[&str] = &[
    "Math",
    "document",
    "Path2D",
    "ImageData",
    "DOMMatrix",
    "DOMMatrixReadOnly",
    "OffscreenCanvas",
    "DOMPoint",
    "DOMPointReadOnly",
    "Uint8ClampedArray",
    "CanvasGradient",
    "CanvasPattern",
    "CanvasRenderingContext2D",
    "OffscreenCanvasRenderingContext2D",
    "HTMLCanvasElement",
    "TextMetrics",
    "Number",
    "String",
    "TypeError",
    "RangeError",
    "async_test",
    "test",
    "promise_test",
    "_addTest",
    "_assertPixel",
    "_assertPixelApprox",
    "_assertSame",
    "_assertDifferent",
    "_assert",
    "assert_throws_dom",
    "assert_throws_js",
    "assert_equals",
    "assert_not_equals",
    "assert_true",
    "assert_false",
    "assert_approx_equals",
    "fetch",
    "createImageBitmap",
];

pub enum HostObj {
    Builtin(&'static str),
    Canvas(usize),
    Context(usize),
    Gradient(RefCell<CanvasGradient>),
    Pattern(RefCell<CanvasPattern>),
    Path(RefCell<Path2D>),
    ImageData(Rc<RefCell<ImageData>>),
    Pixels(Rc<RefCell<ImageData>>),
    Bytes(RefCell<Vec<u8>>),
    Image(Option<Image>),
    Matrix(RefCell<Matrix>),
    Metrics(TextMetrics),
    AsyncTest,
    Response(Vec<u8>),
}

impl HostObj {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Builtin(name) => name,
            Self::Canvas(_) => "HTMLCanvasElement",
            Self::Context(_) => "CanvasRenderingContext2D",
            Self::Gradient(_) => "CanvasGradient",
            Self::Pattern(_) => "CanvasPattern",
            Self::Path(_) => "Path2D",
            Self::ImageData(_) => "ImageData",
            Self::Pixels(_) | Self::Bytes(_) => "Uint8ClampedArray",
            Self::Image(_) => "HTMLImageElement",
            Self::Matrix(_) => "DOMMatrix",
            Self::Metrics(_) => "TextMetrics",
            Self::AsyncTest => "Test",
            Self::Response(_) => "Response",
        }
    }

    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Canvas(a), Self::Canvas(b)) | (Self::Context(a), Self::Context(b)) => a == b,
            (Self::Builtin(a), Self::Builtin(b)) => a == b,
            (Self::Pixels(a), Self::Pixels(b)) | (Self::ImageData(a), Self::ImageData(b)) => {
                Rc::ptr_eq(a, b)
            }
            _ => false,
        }
    }

    pub fn instance_of(&self, class: &str) -> bool {
        let kind = self.kind();
        kind == class
            || (class == "OffscreenCanvasRenderingContext2D" && kind == "CanvasRenderingContext2D")
            || (class == "DOMMatrixReadOnly" && kind == "DOMMatrix")
    }
}

pub struct Entry {
    pub canvas: Canvas2d,
    fill: Option<Value>,
    stroke: Option<Value>,
    stack: Vec<(Option<Value>, Option<Value>)>,
}

impl Entry {
    fn new(width: u32, height: u32) -> Self {
        let mut canvas = Canvas2d::new(width, height);
        canvas.set_font_provider(fonts());
        Self {
            canvas,
            fill: None,
            stroke: None,
            stack: Vec::new(),
        }
    }
}

/// The bundled face plus WPT's `CanvasTest` font (loaded by the tests' `@font-face`).
fn fonts() -> Arc<dyn bmux_canvas::FontProvider> {
    thread_local! {
        static FONTS: Arc<dyn bmux_canvas::FontProvider> = {
            let mut set = bmux_canvas::FontSet::new(Arc::new(bmux_canvas::BundledFonts));
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/wpt/fonts/CanvasTest.ttf");
            if let Ok(data) = std::fs::read(path) {
                set.register(
                    "CanvasTest",
                    bmux_canvas::FontData { data: data.into(), index: 0 },
                    400.0,
                    false,
                );
            }
            Arc::new(set)
        };
    }
    FONTS.with(Clone::clone)
}

pub struct State {
    pub canvases: Vec<Entry>,
    images: String,
    elements: Vec<(String, String)>,
}

impl State {
    pub fn new(width: u32, height: u32, images: &str, elements: Vec<(String, String)>) -> Self {
        Self {
            canvases: vec![Entry::new(width, height)],
            images: images.to_owned(),
            elements,
        }
    }
}

fn host(o: &Value) -> Res<&HostObj> {
    o.host().map_or_else(|| throw("TypeError"), Ok)
}

fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Undefined)
}

fn num(args: &[Value], i: usize) -> f64 {
    arg(args, i).to_number()
}

/// WebIDL `long` (ToInt32).
fn long(v: &Value) -> i64 {
    let n = v.to_number();
    if !n.is_finite() {
        return 0;
    }
    let m = n.trunc().rem_euclid(4_294_967_296.0);
    let m = if m >= 2_147_483_648.0 {
        m - 4_294_967_296.0
    } else {
        m
    };
    m as i64
}

fn dom(e: CanvasError) -> crate::js::Flow {
    crate::js::Flow::Throw(e.name().into())
}

fn pixels_value(data: ImageData) -> Value {
    Value::Host(Rc::new(HostObj::ImageData(Rc::new(RefCell::new(data)))))
}

fn new_host(h: HostObj) -> Value {
    Value::Host(Rc::new(h))
}

/// A Uint8ClampedArray store.
fn clamp_byte(v: &Value) -> u8 {
    let n = v.to_number();
    if n.is_nan() {
        return 0;
    }
    let c = n.clamp(0.0, 255.0);
    // Round half to even.
    let f = c.floor();
    let r = if c - f > 0.5 || (c - f == 0.5 && f % 2.0 != 0.0) {
        f + 1.0
    } else {
        f
    };
    r as u8
}

fn matrix_from(v: &Value) -> Res<Matrix> {
    match v {
        Value::Undefined | Value::Null => Ok(Matrix::IDENTITY),
        Value::Host(h) => match h.as_ref() {
            HostObj::Matrix(m) => Ok(*m.borrow()),
            _ => throw("TypeError"),
        },
        Value::Object(map) => {
            let map = map.borrow();
            let f = |a: &str, b: &str, d: f64| {
                map.get(a)
                    .or_else(|| map.get(b))
                    .map_or(d, Value::to_number)
            };
            Ok(Matrix::new(
                f("a", "m11", 1.0),
                f("b", "m12", 0.0),
                f("c", "m21", 0.0),
                f("d", "m22", 1.0),
                f("e", "m41", 0.0),
                f("f", "m42", 0.0),
            ))
        }
        _ => throw("TypeError"),
    }
}

fn image_source(interp: &Interp, v: &Value) -> Res<Image> {
    match v.host() {
        Some(HostObj::Canvas(i)) => Ok(interp.host.canvases[*i].canvas.to_image()),
        Some(HostObj::Image(Some(img))) => Ok(img.clone()),
        Some(HostObj::Image(None)) => throw("InvalidStateError"),
        _ => throw("TypeError"),
    }
}

fn load_image(state: &State, name: &str) -> Res<Value> {
    let path = format!("{}/{name}", state.images);
    let Ok(bytes) = std::fs::read(&path) else {
        return unsupported(format!("image {name}"));
    };
    Ok(new_host(HostObj::Image(Image::decode(&bytes).ok())))
}

pub fn construct(interp: &mut Interp, name: &str, args: Vec<Value>) -> Res<Value> {
    match name {
        "Path2D" => {
            let path = match args.first() {
                None | Some(Value::Undefined) => Path2D::new(),
                Some(Value::Host(h)) => match h.as_ref() {
                    HostObj::Path(p) => p.borrow().clone(),
                    _ => return throw("TypeError"),
                },
                Some(other) => Path2D::from_svg(&other.to_js_string()),
            };
            Ok(new_host(HostObj::Path(RefCell::new(path))))
        }
        "ImageData" => {
            if let Some(Value::Host(h)) = args.first() {
                let bytes = match h.as_ref() {
                    HostObj::Bytes(b) => b.borrow().clone(),
                    HostObj::Pixels(p) => p.borrow().data().to_vec(),
                    _ => return throw("TypeError"),
                };
                let w =
                    u32::try_from(long(&arg(&args, 1))).map_err(|_| dom(CanvasError::IndexSize))?;
                let h = match args.get(2) {
                    None | Some(Value::Undefined) => None,
                    Some(v) => {
                        Some(u32::try_from(long(v)).map_err(|_| dom(CanvasError::IndexSize))?)
                    }
                };
                return ImageData::from_data(bytes, w, h)
                    .map(pixels_value)
                    .map_err(dom);
            }
            let w = u32::try_from(long(&arg(&args, 0))).map_err(|_| dom(CanvasError::IndexSize))?;
            let h = u32::try_from(long(&arg(&args, 1))).map_err(|_| dom(CanvasError::IndexSize))?;
            ImageData::new(w, h).map(pixels_value).map_err(dom)
        }
        "Uint8ClampedArray" => match args.first() {
            Some(Value::Array(a)) => Ok(new_host(HostObj::Bytes(RefCell::new(
                a.borrow().iter().map(clamp_byte).collect(),
            )))),
            Some(v) => Ok(new_host(HostObj::Bytes(RefCell::new(vec![
                0;
                v.to_number()
                    as usize
            ])))),
            None => Ok(new_host(HostObj::Bytes(RefCell::new(Vec::new())))),
        },
        "DOMMatrix" | "DOMMatrixReadOnly" => {
            let m = match args.first() {
                Some(Value::Array(a)) => {
                    let a = a.borrow();
                    if a.len() != 6 {
                        return unsupported("3D DOMMatrix");
                    }
                    Matrix::new(
                        a[0].to_number(),
                        a[1].to_number(),
                        a[2].to_number(),
                        a[3].to_number(),
                        a[4].to_number(),
                        a[5].to_number(),
                    )
                }
                None | Some(Value::Undefined) => Matrix::IDENTITY,
                Some(_) => return unsupported("DOMMatrix from string"),
            };
            Ok(new_host(HostObj::Matrix(RefCell::new(m))))
        }
        "DOMPoint" | "DOMPointReadOnly" => {
            let mut map = std::collections::BTreeMap::new();
            for (k, name) in ["x", "y", "z", "w"].iter().enumerate() {
                let default = if k == 3 { 1.0 } else { 0.0 };
                let v = args.get(k).map_or(default, Value::to_number);
                map.insert((*name).to_owned(), Value::Num(v));
            }
            Ok(Value::Object(Rc::new(RefCell::new(map))))
        }
        "OffscreenCanvas" => {
            let w = u32::try_from(long(&arg(&args, 0))).unwrap_or(0);
            let h = u32::try_from(long(&arg(&args, 1))).unwrap_or(0);
            interp.host.canvases.push(Entry::new(w, h));
            Ok(new_host(HostObj::Canvas(interp.host.canvases.len() - 1)))
        }
        other => unsupported(format!("new {other}")),
    }
}

fn legacy_error_name(name: &str) -> &str {
    match name {
        "INDEX_SIZE_ERR" => "IndexSizeError",
        "SYNTAX_ERR" => "SyntaxError",
        "INVALID_STATE_ERR" => "InvalidStateError",
        "NOT_SUPPORTED_ERR" => "NotSupportedError",
        "TYPE_MISMATCH_ERR" => "TypeMismatchError",
        "SECURITY_ERR" => "SecurityError",
        other => other,
    }
}

fn expect_throw(interp: &mut Interp, name: &str, f: &Value) -> Res<Value> {
    let Value::Function(f) = f else {
        return unsupported("assert_throws without a function");
    };
    interp.asserts += 1;
    match interp.call_function(f, Vec::new()) {
        Err(crate::js::Flow::Throw(thrown)) if thrown == name => Ok(Value::Undefined),
        Err(crate::js::Flow::Unsupported(u)) => unsupported(u),
        Err(other) => Err(crate::js::Flow::Fail(format!(
            "expected {name}, got {other:?}"
        ))),
        Ok(_) => Err(crate::js::Flow::Fail(format!(
            "expected {name}, nothing thrown"
        ))),
    }
}

fn check(interp: &mut Interp, ok: bool, what: impl FnOnce() -> String) -> Res<Value> {
    interp.asserts += 1;
    if ok {
        Ok(Value::Undefined)
    } else {
        Err(crate::js::Flow::Fail(what()))
    }
}

#[allow(clippy::too_many_lines)]
pub fn call_global(interp: &mut Interp, name: &str, args: Vec<Value>) -> Res<Value> {
    match name {
        "Number" => Ok(Value::Num(num(&args, 0))),
        "String" => Ok(Value::str(&arg(&args, 0).to_js_string())),
        "async_test" => Ok(new_host(HostObj::AsyncTest)),
        "_addTest" | "test" | "promise_test" => {
            let Some(Value::Function(f)) = args.first().cloned() else {
                return unsupported("test without a function");
            };
            let params = if name == "_addTest" {
                vec![new_host(HostObj::Canvas(0)), new_host(HostObj::Context(0))]
            } else {
                vec![new_host(HostObj::AsyncTest)]
            };
            interp.call_function(&f, params).map(|_| Value::Undefined)
        }
        "_assertPixel" | "_assertPixelApprox" => {
            let target = arg(&args, 0);
            let Some(HostObj::Canvas(i)) = target.host() else {
                return unsupported("pixel assertion on a non-canvas");
            };
            let i = *i;
            let (x, y) = (num(&args, 1), num(&args, 2));
            let expected: Vec<f64> = (3..7).map(|k| num(&args, k)).collect();
            let tolerance = if name == "_assertPixel" {
                0.0
            } else {
                num(&args, 7)
            };
            let actual = interp.host.canvases[i].canvas.pixel(x as u32, y as u32);
            let ok = actual
                .iter()
                .zip(&expected)
                .all(|(a, e)| (f64::from(*a) - e).abs() <= tolerance);
            check(interp, ok, || {
                format!("pixel {x},{y} is {actual:?}, expected {expected:?} +/- {tolerance}")
            })
        }
        "_assertSame" | "assert_equals" => {
            let (a, b) = (arg(&args, 0), arg(&args, 1));
            let ok = crate::js::strict_equals(&a, &b);
            check(interp, ok, || format!("{a:?} !== {b:?}"))
        }
        "_assertDifferent" | "assert_not_equals" => {
            let (a, b) = (arg(&args, 0), arg(&args, 1));
            let ok = !crate::js::strict_equals(&a, &b);
            check(interp, ok, || format!("{a:?} === {b:?}"))
        }
        "_assert" | "assert_true" => {
            let ok = arg(&args, 0).truthy();
            check(interp, ok, || {
                format!("assertion failed: {:?}", arg(&args, 1))
            })
        }
        "assert_false" => {
            let ok = !arg(&args, 0).truthy();
            check(interp, ok, || {
                format!("assertion failed: {:?}", arg(&args, 1))
            })
        }
        "assert_approx_equals" => {
            let (a, b, eps) = (num(&args, 0), num(&args, 1), num(&args, 2));
            check(interp, (a - b).abs() <= eps, || {
                format!("{a} not within {eps} of {b}")
            })
        }
        "assert_throws_dom" => {
            let name = arg(&args, 0).to_js_string();
            let f = arg(&args, args.len().saturating_sub(1));
            expect_throw(interp, legacy_error_name(&name), &f)
        }
        "assert_throws_js" => {
            let name = match arg(&args, 0).host() {
                Some(HostObj::Builtin(n)) => (*n).to_owned(),
                _ => return unsupported("assert_throws_js constructor"),
            };
            let f = arg(&args, args.len().saturating_sub(1));
            expect_throw(interp, &name, &f)
        }
        "fetch" => {
            let url = arg(&args, 0).to_js_string();
            let file = url.rsplit('/').next().unwrap_or(&url).to_owned();
            match std::fs::read(format!("{}/{file}", interp.host.images)) {
                Ok(bytes) => Ok(new_host(HostObj::Response(bytes))),
                Err(_) => unsupported(format!("fetch {url}")),
            }
        }
        "createImageBitmap" => {
            let source = arg(&args, 0);
            let image = match source.host() {
                Some(HostObj::Response(bytes)) => Image::decode(bytes).map_err(dom)?,
                Some(HostObj::ImageData(d)) => d.borrow().to_image().map_err(dom)?,
                _ => image_source(interp, &source)?,
            };
            if args.len() > 1 {
                return unsupported("createImageBitmap with a crop rectangle");
            }
            Ok(new_host(HostObj::Image(Some(image))))
        }
        other => unsupported(format!("call {other}")),
    }
}

fn math(name: &str, args: &[Value]) -> Res<Value> {
    let x = num(args, 0);
    Ok(Value::Num(match name {
        "sqrt" => x.sqrt(),
        "sin" => libm::sin(x),
        "cos" => libm::cos(x),
        "tan" => libm::tan(x),
        "atan" => libm::atan(x),
        "atan2" => libm::atan2(x, num(args, 1)),
        "abs" => x.abs(),
        "floor" => x.floor(),
        "ceil" => x.ceil(),
        "round" => (x + 0.5).floor(),
        "trunc" => x.trunc(),
        "pow" => libm::pow(x, num(args, 1)),
        "min" => args
            .iter()
            .map(Value::to_number)
            .fold(f64::INFINITY, f64::min),
        "max" => args
            .iter()
            .map(Value::to_number)
            .fold(f64::NEG_INFINITY, f64::max),
        other => return unsupported(format!("Math.{other}")),
    }))
}

fn style_value(entry: &Entry, fill: bool) -> Value {
    let (obj, style) = if fill {
        (&entry.fill, entry.canvas.fill_style())
    } else {
        (&entry.stroke, entry.canvas.stroke_style())
    };
    if let Some(v) = obj {
        return v.clone();
    }
    match style {
        Style::Color(c) => Value::str(&c.serialize()),
        _ => Value::Undefined,
    }
}

fn metrics_field(m: &TextMetrics, name: &str) -> Option<f64> {
    Some(match name {
        "width" => m.width,
        "actualBoundingBoxLeft" => m.actual_bounding_box_left,
        "actualBoundingBoxRight" => m.actual_bounding_box_right,
        "fontBoundingBoxAscent" => m.font_bounding_box_ascent,
        "fontBoundingBoxDescent" => m.font_bounding_box_descent,
        "actualBoundingBoxAscent" => m.actual_bounding_box_ascent,
        "actualBoundingBoxDescent" => m.actual_bounding_box_descent,
        "emHeightAscent" => m.em_height_ascent,
        "emHeightDescent" => m.em_height_descent,
        "hangingBaseline" => m.hanging_baseline,
        "alphabeticBaseline" => m.alphabetic_baseline,
        "ideographicBaseline" => m.ideographic_baseline,
        _ => return None,
    })
}

#[allow(clippy::too_many_lines)]
pub fn get(interp: &mut Interp, o: &Value, name: &str) -> Res<Value> {
    let h = host(o)?;
    match h {
        HostObj::Builtin("Math") => Ok(Value::Num(match name {
            "PI" => core::f64::consts::PI,
            "E" => core::f64::consts::E,
            "SQRT2" => core::f64::consts::SQRT_2,
            "SQRT1_2" => core::f64::consts::FRAC_1_SQRT_2,
            other => return unsupported(format!("Math.{other}")),
        })),
        HostObj::Builtin("document") => match name {
            "fonts" => Ok(new_host(HostObj::Builtin("fonts"))),
            other => unsupported(format!("document.{other}")),
        },
        HostObj::Builtin("fonts") => match name {
            "ready" => Ok(Value::Undefined),
            other => unsupported(format!("document.fonts.{other}")),
        },
        HostObj::Builtin("Number") => Ok(Value::Num(match name {
            "MAX_VALUE" => f64::MAX,
            "MIN_VALUE" => 5e-324,
            other => return unsupported(format!("Number.{other}")),
        })),
        HostObj::Canvas(i) => {
            let c = &interp.host.canvases[*i].canvas;
            match name {
                "width" => Ok(Value::Num(f64::from(c.width()))),
                "height" => Ok(Value::Num(f64::from(c.height()))),
                other => unsupported(format!("canvas.{other}")),
            }
        }
        HostObj::Context(i) => {
            let entry = &interp.host.canvases[*i];
            let c = &entry.canvas;
            Ok(match name {
                "canvas" => new_host(HostObj::Canvas(*i)),
                "fillStyle" => style_value(entry, true),
                "strokeStyle" => style_value(entry, false),
                "lineWidth" => Value::Num(c.line_width()),
                "lineCap" => Value::str(c.line_cap().as_str()),
                "lineJoin" => Value::str(c.line_join().as_str()),
                "miterLimit" => Value::Num(c.miter_limit()),
                "lineDashOffset" => Value::Num(c.line_dash_offset()),
                "globalAlpha" => Value::Num(c.global_alpha()),
                "globalCompositeOperation" => Value::str(c.global_composite_operation()),
                "shadowBlur" => Value::Num(c.shadow_blur()),
                "shadowColor" => Value::str(&c.shadow_color()),
                "shadowOffsetX" => Value::Num(c.shadow_offset_x()),
                "shadowOffsetY" => Value::Num(c.shadow_offset_y()),
                "font" => Value::str(&c.font()),
                "textAlign" => Value::str(c.text_align().as_str()),
                "textBaseline" => Value::str(c.text_baseline().as_str()),
                "direction" => Value::str(c.direction().as_str()),
                "letterSpacing" => Value::str(c.letter_spacing()),
                "wordSpacing" => Value::str(c.word_spacing()),
                "fontKerning" => Value::str(c.font_kerning().as_str()),
                "fontStretch" => Value::str(c.font_stretch()),
                "fontVariantCaps" => Value::str(c.font_variant_caps()),
                "textRendering" => Value::str(c.text_rendering()),
                "imageSmoothingEnabled" => Value::Bool(c.image_smoothing_enabled()),
                "imageSmoothingQuality" => Value::str(c.image_smoothing_quality().as_str()),
                "filter" => Value::str(c.filter()),
                other => return unsupported(format!("ctx.{other}")),
            })
        }
        HostObj::ImageData(d) => Ok(match name {
            "width" => Value::Num(f64::from(d.borrow().width())),
            "height" => Value::Num(f64::from(d.borrow().height())),
            "data" => new_host(HostObj::Pixels(d.clone())),
            "colorSpace" => Value::str("srgb"),
            other => return unsupported(format!("imageData.{other}")),
        }),
        HostObj::Pixels(d) => match name {
            "length" => Ok(Value::Num(d.borrow().data().len() as f64)),
            other => unsupported(format!("data.{other}")),
        },
        HostObj::Bytes(b) => match name {
            "length" => Ok(Value::Num(b.borrow().len() as f64)),
            other => unsupported(format!("array.{other}")),
        },
        HostObj::Image(img) => {
            let (w, h) = img.as_ref().map_or((0, 0), |i| (i.width(), i.height()));
            match name {
                "width" | "naturalWidth" => Ok(Value::Num(f64::from(w))),
                "height" | "naturalHeight" => Ok(Value::Num(f64::from(h))),
                "complete" => Ok(Value::Bool(true)),
                other => unsupported(format!("img.{other}")),
            }
        }
        HostObj::Matrix(m) => {
            let m = *m.borrow();
            Ok(Value::Num(match name {
                "a" | "m11" => m.a,
                "b" | "m12" => m.b,
                "c" | "m21" => m.c,
                "d" | "m22" => m.d,
                "e" | "m41" => m.e,
                "f" | "m42" => m.f,
                "m33" | "m44" => 1.0,
                "m13" | "m14" | "m23" | "m24" | "m31" | "m32" | "m34" | "m43" => 0.0,
                "is2D" => return Ok(Value::Bool(true)),
                "isIdentity" => return Ok(Value::Bool(m.is_identity())),
                other => return unsupported(format!("matrix.{other}")),
            }))
        }
        HostObj::Metrics(m) => metrics_field(m, name)
            .map(Value::Num)
            .map_or_else(|| unsupported(format!("metrics.{name}")), Ok),
        _ => unsupported(format!("{}.{name}", h.kind())),
    }
}

pub fn get_index(_interp: &mut Interp, o: &Value, index: f64) -> Res<Value> {
    match host(o)? {
        HostObj::Pixels(d) => Ok(d
            .borrow()
            .data()
            .get(index as usize)
            .map_or(Value::Undefined, |v| Value::Num(f64::from(*v)))),
        HostObj::Bytes(b) => Ok(b
            .borrow()
            .get(index as usize)
            .map_or(Value::Undefined, |v| Value::Num(f64::from(*v)))),
        other => unsupported(format!("index into {}", other.kind())),
    }
}

pub fn set_index(_interp: &mut Interp, o: &Value, index: f64, v: Value) -> Res<()> {
    match host(o)? {
        HostObj::Pixels(d) => {
            if let Some(slot) = d.borrow_mut().data_mut().get_mut(index as usize) {
                *slot = clamp_byte(&v);
            }
            Ok(())
        }
        HostObj::Bytes(b) => {
            if let Some(slot) = b.borrow_mut().get_mut(index as usize) {
                *slot = clamp_byte(&v);
            }
            Ok(())
        }
        other => unsupported(format!("index store into {}", other.kind())),
    }
}

fn set_style(entry: &mut Entry, fill: bool, v: Value) {
    let target = if fill {
        &mut entry.fill
    } else {
        &mut entry.stroke
    };
    match v.host() {
        Some(HostObj::Gradient(_) | HostObj::Pattern(_)) => {
            *target = Some(v.clone());
        }
        // Colour objects (`{r, g, b, a}` in 0..1), as Chromium's bindings accept.
        _ if matches!(v, Value::Object(_)) => {
            let Value::Object(map) = &v else { return };
            let map = map.borrow();
            let channel = |k: &str, d: f64| {
                let x = map.get(k).map_or(d, Value::to_number);
                (x.clamp(0.0, 1.0) * 255.0).round() as u8
            };
            let color = bmux_canvas::Rgba::new(
                channel("r", 0.0),
                channel("g", 0.0),
                channel("b", 0.0),
                channel("a", 1.0),
            );
            *target = None;
            if fill {
                entry.canvas.set_fill_style(Style::Color(color));
            } else {
                entry.canvas.set_stroke_style(Style::Color(color));
            }
        }
        _ => {
            let text = v.to_js_string();
            if bmux_canvas::Rgba::parse(&text).is_some() {
                *target = None;
                if fill {
                    entry.canvas.set_fill_color(&text);
                } else {
                    entry.canvas.set_stroke_color(&text);
                }
            }
        }
    }
}

/// Push live gradient / pattern objects into the context before drawing.
fn sync_styles(entry: &mut Entry) {
    let resolve = |v: &Option<Value>| -> Option<Style> {
        match v.as_ref()?.host()? {
            HostObj::Gradient(g) => Some(Style::Gradient(Arc::new(g.borrow().clone()))),
            HostObj::Pattern(p) => Some(Style::Pattern(Arc::new(p.borrow().clone()))),
            _ => None,
        }
    };
    if let Some(s) = resolve(&entry.fill) {
        entry.canvas.set_fill_style(s);
    }
    if let Some(s) = resolve(&entry.stroke) {
        entry.canvas.set_stroke_style(s);
    }
}

#[allow(clippy::too_many_lines)]
pub fn set(interp: &mut Interp, o: &Value, name: &str, v: Value) -> Res<()> {
    match host(o)? {
        HostObj::Canvas(i) => {
            let entry = &mut interp.host.canvases[*i];
            let n = u32::try_from(long(&v)).unwrap_or(0);
            let (w, h) = (entry.canvas.width(), entry.canvas.height());
            match name {
                "width" => entry.canvas.resize(n, h),
                "height" => entry.canvas.resize(w, n),
                other => return unsupported(format!("canvas.{other} =")),
            }
            entry.fill = None;
            entry.stroke = None;
            entry.stack.clear();
            Ok(())
        }
        HostObj::Context(i) => {
            let entry = &mut interp.host.canvases[*i];
            let c = &mut entry.canvas;
            let text = v.to_js_string();
            let n = v.to_number();
            match name {
                "fillStyle" => set_style(entry, true, v),
                "strokeStyle" => set_style(entry, false, v),
                "lineWidth" => c.set_line_width(n),
                "lineCap" => LineCap::parse(&text)
                    .into_iter()
                    .for_each(|x| c.set_line_cap(x)),
                "lineJoin" => LineJoin::parse(&text)
                    .into_iter()
                    .for_each(|x| c.set_line_join(x)),
                "miterLimit" => c.set_miter_limit(n),
                "lineDashOffset" => c.set_line_dash_offset(n),
                "globalAlpha" => c.set_global_alpha(n),
                "globalCompositeOperation" => c.set_global_composite_operation(&text),
                "shadowBlur" => c.set_shadow_blur(n),
                "shadowColor" => c.set_shadow_color(&text),
                "shadowOffsetX" => c.set_shadow_offset_x(n),
                "shadowOffsetY" => c.set_shadow_offset_y(n),
                "font" => c.set_font(&text),
                "textAlign" => TextAlign::parse(&text)
                    .into_iter()
                    .for_each(|x| c.set_text_align(x)),
                "textBaseline" => TextBaseline::parse(&text)
                    .into_iter()
                    .for_each(|x| c.set_text_baseline(x)),
                "direction" => Direction::parse(&text)
                    .into_iter()
                    .for_each(|x| c.set_direction(x)),
                "letterSpacing" => c.set_letter_spacing(&text),
                "wordSpacing" => c.set_word_spacing(&text),
                "fontKerning" => FontKerning::parse(&text)
                    .into_iter()
                    .for_each(|x| c.set_font_kerning(x)),
                "fontStretch" => c.set_font_stretch(&text),
                "fontVariantCaps" => c.set_font_variant_caps(&text),
                "textRendering" => c.set_text_rendering(&text),
                "imageSmoothingEnabled" => c.set_image_smoothing_enabled(v.truthy()),
                "imageSmoothingQuality" => {
                    SmoothingQuality::parse(&text)
                        .into_iter()
                        .for_each(|x| c.set_image_smoothing_quality(x));
                }
                "filter" => c.set_filter(&text),
                other => return unsupported(format!("ctx.{other} =")),
            }
            Ok(())
        }
        HostObj::Matrix(m) => {
            let n = v.to_number();
            let mut m = m.borrow_mut();
            match name {
                "a" | "m11" => m.a = n,
                "b" | "m12" => m.b = n,
                "c" | "m21" => m.c = n,
                "d" | "m22" => m.d = n,
                "e" | "m41" => m.e = n,
                "f" | "m42" => m.f = n,
                other => return unsupported(format!("matrix.{other} =")),
            }
            Ok(())
        }
        other => unsupported(format!("{}.{name} =", other.kind())),
    }
}

fn fill_rule(v: &Value) -> Res<FillRule> {
    match v {
        Value::Undefined => Ok(FillRule::NonZero),
        other => FillRule::parse(&other.to_js_string()).map_or_else(|| throw("TypeError"), Ok),
    }
}

fn radii(v: &Value) -> Res<Vec<Radius>> {
    let one = |v: &Value| -> Res<Radius> {
        match v {
            Value::Object(map) => {
                let map = map.borrow();
                let x = map.get("x").map_or(0.0, Value::to_number);
                let y = map.get("y").map_or(0.0, Value::to_number);
                Ok(Radius::Elliptical(x, y))
            }
            Value::Host(h) => match h.as_ref() {
                HostObj::Matrix(_) => throw("TypeError"),
                _ => unsupported("radius object"),
            },
            other => Ok(Radius::Circular(other.to_number())),
        }
    };
    match v {
        Value::Undefined => Ok(vec![Radius::Circular(0.0)]),
        Value::Array(a) => a.borrow().iter().map(one).collect(),
        other => Ok(vec![one(other)?]),
    }
}

fn path_of(v: &Value) -> Option<Path2D> {
    match v.host()? {
        HostObj::Path(p) => Some(p.borrow().clone()),
        _ => None,
    }
}

/// Path-building methods shared by contexts and `Path2D`.
fn path_method(path: &mut dyn PathTarget, name: &str, args: &[Value]) -> Option<Res<Value>> {
    let n = |i: usize| num(args, i);
    let r = match name {
        "moveTo" => {
            path.move_to(n(0), n(1));
            Ok(())
        }
        "lineTo" => {
            path.line_to(n(0), n(1));
            Ok(())
        }
        "quadraticCurveTo" => {
            path.quad(n(0), n(1), n(2), n(3));
            Ok(())
        }
        "bezierCurveTo" => {
            path.cubic([n(0), n(1), n(2), n(3), n(4), n(5)]);
            Ok(())
        }
        "closePath" => {
            path.close();
            Ok(())
        }
        "rect" => {
            path.rect(n(0), n(1), n(2), n(3));
            Ok(())
        }
        "roundRect" => match radii(&arg(args, 4)) {
            Ok(r) => path.round_rect([n(0), n(1), n(2), n(3)], &r).map_err(dom),
            Err(e) => Err(e),
        },
        "arc" => path
            .ellipse(
                [n(0), n(1), n(2), n(2), 0.0, n(3), n(4)],
                arg(args, 5).truthy(),
            )
            .map_err(dom),
        "ellipse" => path
            .ellipse(
                [n(0), n(1), n(2), n(3), n(4), n(5), n(6)],
                arg(args, 7).truthy(),
            )
            .map_err(dom),
        "arcTo" => path.arc_to([n(0), n(1), n(2), n(3), n(4)]).map_err(dom),
        _ => return None,
    };
    Some(r.map(|()| Value::Undefined))
}

trait PathTarget {
    fn move_to(&mut self, x: f64, y: f64);
    fn line_to(&mut self, x: f64, y: f64);
    fn quad(&mut self, a: f64, b: f64, c: f64, d: f64);
    fn cubic(&mut self, c: [f64; 6]);
    fn close(&mut self);
    fn rect(&mut self, x: f64, y: f64, w: f64, h: f64);
    fn round_rect(&mut self, r: [f64; 4], radii: &[Radius]) -> Result<(), CanvasError>;
    fn ellipse(&mut self, e: [f64; 7], ccw: bool) -> Result<(), CanvasError>;
    fn arc_to(&mut self, a: [f64; 5]) -> Result<(), CanvasError>;
}

impl PathTarget for Canvas2d {
    fn move_to(&mut self, x: f64, y: f64) {
        Self::move_to(self, x, y);
    }
    fn line_to(&mut self, x: f64, y: f64) {
        Self::line_to(self, x, y);
    }
    fn quad(&mut self, a: f64, b: f64, c: f64, d: f64) {
        self.quadratic_curve_to(a, b, c, d);
    }
    fn cubic(&mut self, c: [f64; 6]) {
        self.bezier_curve_to(c[0], c[1], c[2], c[3], c[4], c[5]);
    }
    fn close(&mut self) {
        self.close_path();
    }
    fn rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        Self::rect(self, x, y, w, h);
    }
    fn round_rect(&mut self, r: [f64; 4], radii: &[Radius]) -> Result<(), CanvasError> {
        Self::round_rect(self, r[0], r[1], r[2], r[3], radii)
    }
    fn ellipse(&mut self, e: [f64; 7], ccw: bool) -> Result<(), CanvasError> {
        Self::ellipse(self, e[0], e[1], e[2], e[3], e[4], e[5], e[6], ccw)
    }
    fn arc_to(&mut self, a: [f64; 5]) -> Result<(), CanvasError> {
        Self::arc_to(self, a[0], a[1], a[2], a[3], a[4])
    }
}

impl PathTarget for Path2D {
    fn move_to(&mut self, x: f64, y: f64) {
        Self::move_to(self, x, y);
    }
    fn line_to(&mut self, x: f64, y: f64) {
        Self::line_to(self, x, y);
    }
    fn quad(&mut self, a: f64, b: f64, c: f64, d: f64) {
        self.quadratic_curve_to(a, b, c, d);
    }
    fn cubic(&mut self, c: [f64; 6]) {
        self.bezier_curve_to(c[0], c[1], c[2], c[3], c[4], c[5]);
    }
    fn close(&mut self) {
        Self::close(self);
    }
    fn rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        Self::rect(self, x, y, w, h);
    }
    fn round_rect(&mut self, r: [f64; 4], radii: &[Radius]) -> Result<(), CanvasError> {
        Self::round_rect(self, r[0], r[1], r[2], r[3], radii)
    }
    fn ellipse(&mut self, e: [f64; 7], ccw: bool) -> Result<(), CanvasError> {
        Self::ellipse(self, e[0], e[1], e[2], e[3], e[4], e[5], e[6], ccw)
    }
    fn arc_to(&mut self, a: [f64; 5]) -> Result<(), CanvasError> {
        Self::arc_to(self, a[0], a[1], a[2], a[3], a[4])
    }
}

#[allow(clippy::too_many_lines)]
pub fn call_method(interp: &mut Interp, o: &Value, name: &str, args: Vec<Value>) -> Res<Value> {
    let h = host(o)?;
    match h {
        HostObj::Builtin("Math") => math(name, &args),
        HostObj::Builtin("fonts") => match name {
            "add" | "load" => Ok(Value::Undefined),
            other => unsupported(format!("document.fonts.{other}")),
        },
        HostObj::Builtin("document") => match name {
            "createElement" if arg(&args, 0).to_js_string() == "canvas" => {
                interp.host.canvases.push(Entry::new(300, 150));
                Ok(new_host(HostObj::Canvas(interp.host.canvases.len() - 1)))
            }
            "getElementById" => {
                let id = arg(&args, 0).to_js_string();
                if id == "c" {
                    return Ok(new_host(HostObj::Canvas(0)));
                }
                let file = interp
                    .host
                    .elements
                    .iter()
                    .find(|(k, _)| *k == id)
                    .map_or(id.clone(), |(_, v)| v.clone());
                load_image(&interp.host, &file)
            }
            other => unsupported(format!("document.{other}")),
        },
        HostObj::Canvas(i) => match name {
            "getContext" => {
                if arg(&args, 0).to_js_string() == "2d" {
                    Ok(new_host(HostObj::Context(*i)))
                } else {
                    Ok(Value::Null)
                }
            }
            "toDataURL" => {
                let mime = match args.first() {
                    Some(Value::Str(s)) => Some(s.to_string()),
                    _ => None,
                };
                Ok(Value::str(
                    &interp.host.canvases[*i].canvas.to_data_url(mime.as_deref()),
                ))
            }
            other => unsupported(format!("canvas.{other}()")),
        },
        HostObj::Gradient(g) => match name {
            "addColorStop" => {
                let offset = num(&args, 0);
                if !offset.is_finite() {
                    return throw("TypeError");
                }
                g.borrow_mut()
                    .add_color_stop(offset, &arg(&args, 1).to_js_string())
                    .map(|()| Value::Undefined)
                    .map_err(dom)
            }
            other => unsupported(format!("gradient.{other}")),
        },
        HostObj::Pattern(p) => match name {
            "setTransform" => {
                let m = matrix_from(&arg(&args, 0))?;
                p.borrow_mut().set_transform(m);
                Ok(Value::Undefined)
            }
            other => unsupported(format!("pattern.{other}")),
        },
        HostObj::Path(p) => {
            if name == "addPath" {
                let Some(other) = path_of(&arg(&args, 0)) else {
                    return throw("TypeError");
                };
                let m = match args.get(1) {
                    None | Some(Value::Undefined) => None,
                    Some(v) => Some(matrix_from(v)?),
                };
                p.borrow_mut().add_path(&other, m.as_ref());
                return Ok(Value::Undefined);
            }
            let mut path = p.borrow_mut();
            path_method(&mut *path, name, &args)
                .unwrap_or_else(|| unsupported(format!("Path2D.{name}")))
        }
        HostObj::Matrix(m) => match name {
            "multiplySelf" | "multiply" => {
                let other = matrix_from(&arg(&args, 0))?;
                let r = m.borrow().multiply(&other);
                if name == "multiplySelf" {
                    *m.borrow_mut() = r;
                    Ok(o.clone())
                } else {
                    Ok(new_host(HostObj::Matrix(RefCell::new(r))))
                }
            }
            other => unsupported(format!("matrix.{other}")),
        },
        HostObj::Context(i) => context_method(interp, *i, name, args),
        HostObj::Response(bytes) if name == "blob" => {
            Ok(new_host(HostObj::Response(bytes.clone())))
        }
        HostObj::AsyncTest => match name {
            "done" => Ok(Value::Undefined),
            other => unsupported(format!("t.{other}")),
        },
        _ => unsupported(format!("{}.{name}()", h.kind())),
    }
}

#[allow(clippy::too_many_lines)]
fn context_method(interp: &mut Interp, i: usize, name: &str, args: Vec<Value>) -> Res<Value> {
    let n = |k: usize| num(&args, k);
    // Arguments that need other canvases resolve before borrowing this one.
    let source = match name {
        "drawImage" | "createPattern" => match args.first() {
            None | Some(Value::Undefined | Value::Null) => return throw("TypeError"),
            Some(v) => Some(image_source(interp, v)?),
        },
        _ => None,
    };
    let entry = &mut interp.host.canvases[i];
    if let Some(r) = path_method(&mut entry.canvas, name, &args) {
        return r;
    }
    sync_styles(entry);
    let c = &mut entry.canvas;
    let undefined = Ok(Value::Undefined);
    match name {
        "save" => {
            entry.stack.push((entry.fill.clone(), entry.stroke.clone()));
            c.save();
            undefined
        }
        "restore" => {
            if let Some((f, s)) = entry.stack.pop() {
                entry.fill = f;
                entry.stroke = s;
            }
            c.restore();
            undefined
        }
        "reset" => {
            entry.fill = None;
            entry.stroke = None;
            entry.stack.clear();
            c.reset();
            undefined
        }
        "isContextLost" => Ok(Value::Bool(c.is_context_lost())),
        "scale" => {
            c.scale(n(0), n(1));
            undefined
        }
        "rotate" => {
            c.rotate(n(0));
            undefined
        }
        "translate" => {
            c.translate(n(0), n(1));
            undefined
        }
        "transform" => {
            c.transform(n(0), n(1), n(2), n(3), n(4), n(5));
            undefined
        }
        "setTransform" => {
            if args.len() >= 6 {
                c.set_transform(Matrix::new(n(0), n(1), n(2), n(3), n(4), n(5)));
            } else {
                let m = matrix_from(&arg(&args, 0))?;
                if !m.is_finite() {
                    return throw("TypeError");
                }
                c.set_transform(m);
            }
            undefined
        }
        "resetTransform" => {
            c.reset_transform();
            undefined
        }
        "getTransform" => Ok(new_host(HostObj::Matrix(RefCell::new(c.get_transform())))),
        "beginPath" => {
            c.begin_path();
            undefined
        }
        "fill" | "clip" => {
            let (path, rule) = match path_of(&arg(&args, 0)) {
                Some(p) => (Some(p), fill_rule(&arg(&args, 1))?),
                None => (None, fill_rule(&arg(&args, 0))?),
            };
            match (name, path) {
                ("fill", Some(p)) => c.fill_path(&p, rule),
                ("fill", None) => c.fill(rule),
                (_, Some(p)) => c.clip_path(&p, rule),
                (_, None) => c.clip(rule),
            }
            undefined
        }
        "stroke" => {
            match path_of(&arg(&args, 0)) {
                Some(p) => c.stroke_path(&p),
                None => c.stroke(),
            }
            undefined
        }
        "isPointInPath" => {
            let r = match path_of(&arg(&args, 0)) {
                Some(p) => c.is_point_in_path2d(&p, n(1), n(2), fill_rule(&arg(&args, 3))?),
                None => c.is_point_in_path(n(0), n(1), fill_rule(&arg(&args, 2))?),
            };
            Ok(Value::Bool(r))
        }
        "isPointInStroke" => {
            let r = match path_of(&arg(&args, 0)) {
                Some(p) => c.is_point_in_stroke_path(&p, n(1), n(2)),
                None => c.is_point_in_stroke(n(0), n(1)),
            };
            Ok(Value::Bool(r))
        }
        "fillRect" => {
            c.fill_rect(n(0), n(1), n(2), n(3));
            undefined
        }
        "strokeRect" => {
            c.stroke_rect(n(0), n(1), n(2), n(3));
            undefined
        }
        "clearRect" => {
            c.clear_rect(n(0), n(1), n(2), n(3));
            undefined
        }
        "setLineDash" => {
            let Value::Array(a) = arg(&args, 0) else {
                return throw("TypeError");
            };
            let values: Vec<f64> = a.borrow().iter().map(Value::to_number).collect();
            c.set_line_dash(&values);
            undefined
        }
        "getLineDash" => Ok(Value::Array(Rc::new(RefCell::new(
            c.line_dash().iter().map(|v| Value::Num(*v)).collect(),
        )))),
        "fillText" | "strokeText" => {
            let text = arg(&args, 0).to_js_string();
            let max = match args.get(3) {
                None | Some(Value::Undefined) => None,
                Some(v) => Some(v.to_number()),
            };
            if name == "fillText" {
                c.fill_text(&text, n(1), n(2), max);
            } else {
                c.stroke_text(&text, n(1), n(2), max);
            }
            undefined
        }
        "measureText" => Ok(new_host(HostObj::Metrics(
            c.measure_text(&arg(&args, 0).to_js_string()),
        ))),
        "drawImage" => {
            let image = source.expect("resolved above");
            let r = match args.len() {
                3 => c.draw_image(&image, n(1), n(2)),
                5 => c.draw_image_scaled(&image, n(1), n(2), n(3), n(4)),
                9 => c.draw_image_rect(&image, [n(1), n(2), n(3), n(4)], [n(5), n(6), n(7), n(8)]),
                _ => return throw("TypeError"),
            };
            r.map(|()| Value::Undefined).map_err(dom)
        }
        "createLinearGradient" => c
            .create_linear_gradient(n(0), n(1), n(2), n(3))
            .map(|g| new_host(HostObj::Gradient(RefCell::new(g))))
            .map_err(dom),
        "createRadialGradient" => c
            .create_radial_gradient((n(0), n(1), n(2)), (n(3), n(4), n(5)))
            .map(|g| new_host(HostObj::Gradient(RefCell::new(g))))
            .map_err(dom),
        "createConicGradient" => c
            .create_conic_gradient(n(0), n(1), n(2))
            .map(|g| new_host(HostObj::Gradient(RefCell::new(g))))
            .map_err(dom),
        "createPattern" => {
            let image = source.expect("resolved above");
            let repetition = match arg(&args, 1) {
                Value::Null | Value::Undefined => String::new(),
                other => other.to_js_string(),
            };
            c.create_pattern(&image, &repetition)
                .map(|p| new_host(HostObj::Pattern(RefCell::new(p))))
                .map_err(dom)
        }
        "createImageData" => {
            if let Some(HostObj::ImageData(d)) = arg(&args, 0).host() {
                let d = d.borrow();
                return ImageData::new(d.width(), d.height())
                    .map(pixels_value)
                    .map_err(dom);
            }
            if args.len() < 2 {
                return throw("TypeError");
            }
            c.create_image_data(long(&args[0]), long(&args[1]))
                .map(pixels_value)
                .map_err(dom)
        }
        "getImageData" => {
            if args.len() < 4 {
                return throw("TypeError");
            }
            c.get_image_data(
                long(&args[0]),
                long(&args[1]),
                long(&args[2]),
                long(&args[3]),
            )
            .map(pixels_value)
            .map_err(dom)
        }
        "putImageData" => {
            let first = arg(&args, 0);
            let Some(HostObj::ImageData(d)) = first.host() else {
                return throw("TypeError");
            };
            let d = d.borrow().clone();
            match args.len() {
                3 => c.put_image_data(&d, long(&args[1]), long(&args[2])),
                7 => c.put_image_data_dirty(
                    &d,
                    long(&args[1]),
                    long(&args[2]),
                    [
                        long(&args[3]),
                        long(&args[4]),
                        long(&args[5]),
                        long(&args[6]),
                    ],
                ),
                _ => return throw("TypeError"),
            }
            undefined
        }
        other => unsupported(format!("ctx.{other}()")),
    }
}

/// Read back a pixel of canvas 0.
pub fn pixel(state: &State, x: u32, y: u32) -> [u8; 4] {
    state.canvases[0].canvas.pixel(x, y)
}
