//! Drawing is the same with every SIMD level: styles, compositing, clips, shadows and filters.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::sync::Arc;

use bmux_canvas::{Canvas2d, FillRule, Image, Matrix, Rgba, SmoothingQuality, Style};
use bmux_cpu_dispatch::testing::for_each_tier;

const SIDE: u32 = 97;

const OPERATIONS: [&str; 27] = [
    "clear",
    "source-over",
    "source-in",
    "source-out",
    "source-atop",
    "destination-over",
    "destination-in",
    "destination-out",
    "destination-atop",
    "lighter",
    "copy",
    "xor",
    "multiply",
    "screen",
    "overlay",
    "darken",
    "lighten",
    "color-dodge",
    "color-burn",
    "hard-light",
    "soft-light",
    "difference",
    "exclusion",
    "hue",
    "saturation",
    "color",
    "luminosity",
];

const FILTERS: [&str; 9] = [
    "none",
    "blur(0.7px)",
    "blur(2.6px)",
    "blur(9px)",
    "drop-shadow(3.4px -2.7px 1.5px rgba(200, 30, 90, 0.7))",
    "grayscale(70%) contrast(1.4)",
    "hue-rotate(77deg) saturate(1.8)",
    "invert(80%) opacity(60%)",
    "sepia(90%) brightness(1.3)",
];

/// Smooth and sharp colours, some see-through.
fn image() -> Image {
    let bytes: Vec<u8> = (0..23_u8)
        .flat_map(|y| {
            (0..19_u8).flat_map(move |x| {
                [
                    x * 13,
                    y * 11,
                    if (x ^ y) & 4 == 0 { 20 } else { 230 },
                    255 - x.wrapping_mul(y),
                ]
            })
        })
        .collect();
    Image::from_straight(19, 23, &bytes).unwrap()
}

/// One style of each kind of paint.
fn styles(canvas: &Canvas2d) -> Vec<Style> {
    let gradients = [
        canvas.create_linear_gradient(10., 5., 80., 60.).unwrap(),
        canvas
            .create_radial_gradient((40., 40., 5.), (50., 55., 45.))
            .unwrap(),
        canvas
            .create_radial_gradient((10., 10., 4.), (60., 50., 12.))
            .unwrap(),
        canvas.create_conic_gradient(0.4, 45., 50.).unwrap(),
    ];
    let mut styles = vec![Style::Color(Rgba::BLACK)];
    for mut gradient in gradients {
        gradient.add_color_stop(0.1, "#f40c").unwrap();
        gradient.add_color_stop(0.5, "#2fa").unwrap();
        gradient.add_color_stop(0.9, "#03f8").unwrap();
        styles.push(Style::Gradient(Arc::new(gradient)));
    }
    for repetition in ["repeat", "repeat-x", "no-repeat"] {
        styles.push(Style::Pattern(Arc::new(
            canvas.create_pattern(&image(), repetition).unwrap(),
        )));
    }
    styles
}

/// A canvas with something under the drawing.
fn background() -> Canvas2d {
    let mut canvas = Canvas2d::new(SIDE, SIDE);
    canvas.set_fill_color("rgba(60, 120, 200, 0.6)");
    canvas.fill_rect(5.5, 3.2, 60., 80.);
    canvas.set_fill_color("#fd8");
    canvas.fill_rect(30., 40., 50.7, 33.3);
    canvas
}

fn blob(canvas: &mut Canvas2d) {
    canvas.begin_path();
    canvas.move_to(8.3, 12.);
    canvas.bezier_curve_to(120., -10., 60., 50., 91., 88.);
    canvas.bezier_curve_to(20., 120., 70., 40., 8.3, 12.);
    canvas.close_path();
}

/// Every drawing, by name.
fn drawings() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut keep =
        |name: String, canvas: &Canvas2d| out.push((name, canvas.surface().data.clone()));
    let styles = styles(&Canvas2d::new(1, 1));
    for (i, operation) in OPERATIONS.iter().enumerate() {
        for clipped in [false, true] {
            let mut canvas = background();
            if clipped {
                canvas.begin_path();
                canvas.rect(20.5, 10., 55., 70.2);
                canvas.clip(FillRule::NonZero);
            }
            canvas.set_global_composite_operation(operation);
            canvas.set_global_alpha(0.9);
            canvas.set_fill_style(styles[i % styles.len()].clone());
            blob(&mut canvas);
            canvas.fill(FillRule::EvenOdd);
            keep(format!("{operation}, clipped: {clipped}"), &canvas);
        }
    }
    for (i, style) in styles.iter().enumerate() {
        for quality in [
            None,
            Some(SmoothingQuality::Low),
            Some(SmoothingQuality::High),
        ] {
            let mut canvas = background();
            canvas.set_image_smoothing_enabled(quality.is_some());
            canvas.set_image_smoothing_quality(quality.unwrap_or_default());
            canvas.transform(1.1, 0.2, -0.3, 0.9, 9., -4.);
            canvas.set_fill_style(style.clone());
            canvas.set_stroke_style(style.clone());
            canvas.fill_rect(10., 15., 60., 50.);
            canvas.set_line_width(5.);
            blob(&mut canvas);
            canvas.stroke();
            canvas
                .draw_image_scaled(&image(), -4., 30., 50., 41.)
                .unwrap();
            keep(format!("style {i}, {quality:?}"), &canvas);
        }
    }
    for filter in FILTERS {
        for shadow in [0., 1.8, 7.] {
            let mut canvas = background();
            canvas.set_filter(filter);
            if shadow > 0. {
                canvas.set_shadow_color("#207c");
                canvas.set_shadow_blur(shadow);
                canvas.set_shadow_offset_x(4.6);
                canvas.set_shadow_offset_y(-3.);
            }
            canvas.set_transform(Matrix::IDENTITY);
            canvas.set_fill_style(styles[1].clone());
            blob(&mut canvas);
            canvas.fill(FillRule::NonZero);
            keep(format!("{filter}, shadow {shadow}"), &canvas);
        }
    }
    out
}

#[test]
fn every_tier_draws_alike() {
    let mut first = None;
    for_each_tier(|tier| {
        let drawings = drawings();
        let first = first.get_or_insert_with(|| drawings.clone());
        for ((name, expected), (_, actual)) in first.iter().zip(&drawings) {
            assert!(
                expected.iter().any(|&v| v != 0) || name.starts_with("clear"),
                "{name}"
            );
            assert!(expected == actual, "{tier}: {name}");
        }
    });
}
