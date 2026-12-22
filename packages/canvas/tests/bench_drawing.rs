//! Canvas drawing times, for `scripts/bench-kernels.sh`. Rates count the canvas's bytes.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::sync::Arc;

use bmux_canvas::{Canvas2d, FillRule, Image, Rgba, Style};
use bmux_cpu_dispatch::testing::{report_header, report_throughput};

#[test]
#[ignore = "benchmark"]
fn bench_kernels() {
    const WIDTH: u32 = 1000;
    const HEIGHT: u32 = 600;
    let mut canvas = Canvas2d::new(WIDTH, HEIGHT);
    let bytes = canvas.surface().data.len();
    canvas.set_fill_color("#eee");
    canvas.fill_rect(0., 0., 1000., 600.);
    let mut linear = canvas.create_linear_gradient(0., 0., 900., 500.).unwrap();
    let mut radial = canvas
        .create_radial_gradient((400., 300., 10.), (500., 300., 500.))
        .unwrap();
    for gradient in [&mut linear, &mut radial] {
        gradient.add_color_stop(0., "#f408").unwrap();
        gradient.add_color_stop(1., "#04f").unwrap();
    }
    let pixels: Vec<u8> = (0..256 * 256 * 4_u32)
        .map(|i| (i.wrapping_mul(i) >> 7).to_le_bytes()[0])
        .collect();
    let image = Image::from_straight(256, 256, &pixels).unwrap();
    let color = Style::Color(Rgba {
        r: 40,
        g: 40,
        b: 200,
        a: 130,
    });
    report_header();
    let (linear, radial) = (Arc::new(linear), Arc::new(radial));
    for (label, style, operation) in [
        ("solid", color.clone(), "source-over"),
        ("solid, multiply", color.clone(), "multiply"),
        ("linear gradient", Style::Gradient(linear), "source-over"),
        ("radial gradient", Style::Gradient(radial), "source-over"),
    ] {
        canvas.set_fill_style(style);
        canvas.set_global_composite_operation(operation);
        canvas.begin_path();
        canvas
            .ellipse(500., 300., 480., 290., 0., 0., 6.3, false)
            .unwrap();
        report_throughput(
            &format!("canvas fill {label}, ellipse in 1000x600"),
            bytes,
            || {
                canvas.fill(FillRule::NonZero);
            },
        );
    }
    canvas.set_global_composite_operation("source-over");
    report_throughput("canvas scaled image, 256x256 to 1000x600", bytes, || {
        canvas
            .draw_image_scaled(&image, 0., 0., 1000., 600.)
            .unwrap();
    });
    canvas.set_fill_style(color);
    for radius in [1.5, 8.] {
        canvas.set_filter(&format!("blur({radius}px)"));
        report_throughput(&format!("canvas blur {radius} px, 900x500"), bytes, || {
            canvas.fill_rect(50., 50., 900., 500.);
        });
    }
}
