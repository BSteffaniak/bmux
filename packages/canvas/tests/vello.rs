//! Pixel comparison against the `vello_cpu` canvas that `bmux_html` draws with today.
//!
//! Each fixture in `tests/fixtures/vello/` is a trace of the `bmux_html` `Canvas2d` calls a
//! page made (`*.trace`) and the bitmap `vello_cpu` produced for it (`*.png`). The trace is
//! replayed through the mapping the README documents for the switch to `bmux_canvas`, and
//! the result is compared perceptually: both images are composited over white, smoothed
//! with a 3×3 box (tolerating sub-pixel anti-aliasing differences), and compared by
//! per-pixel maximum channel difference.
//!
//! - `chartjs`: the last animation frame of Chart.js 4.4.1 (a bar and line chart with a
//!   legend, grid, ticks and labels; 800×400) from `bmux_html`'s `libraries` test.
//! - `shapes`: a hand-written trace covering gradients, arcs, Béziers, dashes, transforms,
//!   global alpha, clipping, ellipses, text alignment and baselines, `arcTo` and even-odd
//!   fills.

use std::sync::Arc;

use bmux_canvas::{
    Canvas2d, CanvasGradient, Direction, FillRule, LineCap, LineJoin, Matrix, Radius, Style,
    TextAlign, TextBaseline,
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/vello");

fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn numbers(text: &str) -> Vec<f64> {
    text.split(',')
        .filter(|v| !v.is_empty())
        .map(|v| v.parse().expect("number"))
        .collect()
}

fn number(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

/// `bmux_html::canvas::Canvas2d::set`, mapped onto `bmux_canvas`.
fn set(
    canvas: &mut Canvas2d,
    gradients: &[Arc<CanvasGradient>],
    property: &str,
    kind: &str,
    value: &str,
) {
    if kind == "G" {
        let Some(gradient) = value.parse::<usize>().ok().and_then(|i| gradients.get(i)) else {
            return;
        };
        let style = Style::Gradient(gradient.clone());
        match property {
            "fillStyle" => canvas.set_fill_style(style),
            "strokeStyle" => canvas.set_stroke_style(style),
            _ => {}
        }
        return;
    }
    let text = value.trim();
    match property {
        "fillStyle" => canvas.set_fill_color(text),
        "strokeStyle" => canvas.set_stroke_color(text),
        "lineWidth" => number(text)
            .into_iter()
            .for_each(|v| canvas.set_line_width(v)),
        "miterLimit" => number(text)
            .into_iter()
            .for_each(|v| canvas.set_miter_limit(v)),
        "lineDashOffset" => number(text)
            .into_iter()
            .for_each(|v| canvas.set_line_dash_offset(v)),
        "globalAlpha" => number(text)
            .into_iter()
            .for_each(|v| canvas.set_global_alpha(v)),
        "lineCap" => LineCap::parse(text)
            .into_iter()
            .for_each(|v| canvas.set_line_cap(v)),
        "lineJoin" => LineJoin::parse(text)
            .into_iter()
            .for_each(|v| canvas.set_line_join(v)),
        "font" => canvas.set_font(text),
        "textAlign" => TextAlign::parse(text)
            .into_iter()
            .for_each(|v| canvas.set_text_align(v)),
        "textBaseline" => TextBaseline::parse(text)
            .into_iter()
            .for_each(|v| canvas.set_text_baseline(v)),
        "direction" => Direction::parse(text)
            .into_iter()
            .for_each(|v| canvas.set_direction(v)),
        "globalCompositeOperation" => canvas.set_global_composite_operation(text),
        _ => {}
    }
}

/// `bmux_html::canvas::Canvas2d::create_gradient`, mapped onto `bmux_canvas`.
fn gradient(canvas: &Canvas2d, kind: &str, args: &[f64], stops: &str) -> Option<CanvasGradient> {
    let arg = |i: usize| args.get(i).copied().unwrap_or(0.0);
    let mut gradient = match kind {
        "radial" => canvas
            .create_radial_gradient((arg(0), arg(1), arg(2)), (arg(3), arg(4), arg(5)))
            .ok()?,
        "conic" => canvas.create_conic_gradient(arg(0), arg(1), arg(2)).ok()?,
        _ => canvas
            .create_linear_gradient(arg(0), arg(1), arg(2), arg(3))
            .ok()?,
    };
    for stop in stops.split('|').filter(|s| !s.is_empty()) {
        let (offset, color) = stop.split_once('=')?;
        let _ = gradient.add_color_stop(offset.parse().ok()?, &unescape(color));
    }
    Some(gradient)
}

/// `bmux_html::canvas::Canvas2d::call`, mapped onto `bmux_canvas`.
fn call(canvas: &mut Canvas2d, method: &str, args: &[f64], text: Option<&str>) {
    let arg = |i: usize| args.get(i).copied().unwrap_or(0.0);
    let rule = || {
        if (arg(0) - 1.0).abs() < f64::EPSILON {
            FillRule::EvenOdd
        } else {
            FillRule::NonZero
        }
    };
    match method {
        "save" => canvas.save(),
        "restore" => canvas.restore(),
        "reset" => canvas.reset(),
        "translate" => canvas.translate(arg(0), arg(1)),
        "scale" => canvas.scale(arg(0), arg(1)),
        "rotate" => canvas.rotate(arg(0)),
        "transform" => canvas.transform(arg(0), arg(1), arg(2), arg(3), arg(4), arg(5)),
        "setTransform" => {
            canvas.set_transform(Matrix::new(arg(0), arg(1), arg(2), arg(3), arg(4), arg(5)))
        }
        "resetTransform" => canvas.reset_transform(),
        "setLineDash" => canvas.set_line_dash(args),
        "beginPath" => canvas.begin_path(),
        "closePath" => canvas.close_path(),
        "moveTo" => canvas.move_to(arg(0), arg(1)),
        "lineTo" => canvas.line_to(arg(0), arg(1)),
        "quadraticCurveTo" => canvas.quadratic_curve_to(arg(0), arg(1), arg(2), arg(3)),
        "bezierCurveTo" => canvas.bezier_curve_to(arg(0), arg(1), arg(2), arg(3), arg(4), arg(5)),
        "rect" => canvas.rect(arg(0), arg(1), arg(2), arg(3)),
        "roundRect" => {
            let _ = canvas.round_rect(arg(0), arg(1), arg(2), arg(3), &[Radius::Circular(arg(4))]);
        }
        "arc" => {
            let _ = canvas.arc(arg(0), arg(1), arg(2), arg(3), arg(4), arg(5) != 0.0);
        }
        "ellipse" => {
            let _ = canvas.ellipse(
                arg(0),
                arg(1),
                arg(2),
                arg(3),
                arg(4),
                arg(5),
                arg(6),
                arg(7) != 0.0,
            );
        }
        "arcTo" => {
            let _ = canvas.arc_to(arg(0), arg(1), arg(2), arg(3), arg(4));
        }
        "fill" => canvas.fill(rule()),
        "stroke" => canvas.stroke(),
        "clip" => canvas.clip(rule()),
        "fillRect" => canvas.fill_rect(arg(0), arg(1), arg(2), arg(3)),
        "strokeRect" => canvas.stroke_rect(arg(0), arg(1), arg(2), arg(3)),
        "clearRect" => canvas.clear_rect(arg(0), arg(1), arg(2), arg(3)),
        "fillText" => canvas.fill_text(text.unwrap_or(""), arg(0), arg(1), args.get(2).copied()),
        "strokeText" => {
            canvas.stroke_text(text.unwrap_or(""), arg(0), arg(1), args.get(2).copied())
        }
        other => panic!("unmapped method {other}"),
    }
}

fn replay(name: &str) -> Canvas2d {
    let trace = std::fs::read_to_string(format!("{FIXTURES}/{name}.trace")).expect("trace");
    let mut canvas = Canvas2d::new(0, 0);
    let mut gradients = Vec::new();
    for line in trace.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields[0] {
            "new" => {
                canvas = Canvas2d::new(fields[1].parse().unwrap(), fields[2].parse().unwrap());
                gradients.clear();
            }
            "set" => set(
                &mut canvas,
                &gradients,
                fields[1],
                fields[2],
                &unescape(fields[3]),
            ),
            "gradient" => {
                let built = gradient(&canvas, fields[1], &numbers(fields[2]), fields[3]);
                gradients.push(Arc::new(built.expect("gradient")));
            }
            "call" => {
                let text = fields.get(3).map(|t| unescape(t)).filter(|t| !t.is_empty());
                call(
                    &mut canvas,
                    fields[1],
                    &numbers(fields.get(2).copied().unwrap_or("")),
                    text.as_deref(),
                );
            }
            other => panic!("unknown trace record {other}"),
        }
    }
    canvas
}

/// Straight RGBA composited over white, as 0..255 RGB.
fn over_white(rgba: &[u8]) -> Vec<[f32; 3]> {
    rgba.chunks(4)
        .map(|p| {
            let a = f32::from(p[3]) / 255.0;
            [0, 1, 2].map(|k| f32::from(p[k]).mul_add(a, 255.0 * (1.0 - a)))
        })
        .collect()
}

fn smooth(pixels: &[[f32; 3]], width: usize, height: usize) -> Vec<[f32; 3]> {
    let mut out = vec![[0.0; 3]; pixels.len()];
    for y in 0..height {
        for x in 0..width {
            let mut sum = [0.0f32; 3];
            let mut count = 0.0f32;
            for dy in -1i64..=1 {
                for dx in -1i64..=1 {
                    let (nx, ny) = (x as i64 + dx, y as i64 + dy);
                    if nx < 0 || ny < 0 || nx >= width as i64 || ny >= height as i64 {
                        continue;
                    }
                    let p = pixels[ny as usize * width + nx as usize];
                    for k in 0..3 {
                        sum[k] += p[k];
                    }
                    count += 1.0;
                }
            }
            out[y * width + x] = sum.map(|v| v / count);
        }
    }
    out
}

struct Difference {
    mean: f32,
    /// Share of pixels differing by more than 48 (of 255) after smoothing.
    over: f32,
}

fn compare(name: &str) -> Difference {
    let canvas = replay(name);
    let png = std::fs::read(format!("{FIXTURES}/{name}.png")).expect("png");
    let reference = bmux_raster::decode(&png, 4096, 4096, 1 << 28).expect("decode");
    assert_eq!(
        (canvas.width(), canvas.height()),
        (reference.width, reference.height)
    );
    let (w, h) = (reference.width as usize, reference.height as usize);
    let ours = smooth(&over_white(&canvas.surface().to_straight()), w, h);
    let theirs = smooth(&over_white(&reference.rgba), w, h);
    let mut total = 0.0f32;
    let mut over = 0usize;
    for (a, b) in ours.iter().zip(&theirs) {
        let d = (0..3).map(|k| (a[k] - b[k]).abs()).fold(0.0f32, f32::max);
        total += d;
        if d > 48.0 {
            over += 1;
        }
    }
    let n = (w * h) as f32;
    let diff = Difference {
        mean: total / n,
        over: over as f32 / n,
    };
    eprintln!(
        "{name}: mean difference {:.3}/255, {:.3}% of pixels over 48",
        diff.mean,
        diff.over * 100.0
    );
    if let Some(dir) = std::env::var_os("CANVAS_DUMP") {
        let png = bmux_raster::encode_png(
            canvas.width(),
            canvas.height(),
            4,
            &canvas.surface().to_straight(),
        )
        .expect("encode");
        std::fs::write(
            std::path::Path::new(&dir).join(format!("{name}.bmux.png")),
            png,
        )
        .expect("write");
    }
    diff
}

#[test]
fn chart_js_matches_vello() {
    let diff = compare("chartjs");
    assert!(diff.mean < 0.5, "mean {}", diff.mean);
    assert!(diff.over < 0.0005, "over {}", diff.over);
}

#[test]
fn shapes_match_vello() {
    let diff = compare("shapes");
    assert!(diff.mean < 2.5, "mean {}", diff.mean);
    assert!(diff.over < 0.01, "over {}", diff.over);
}
