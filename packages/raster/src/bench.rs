//! Codec and pixel kernel throughput, for `scripts/bench-kernels.sh`. Rates count decoded RGBA
//! bytes, whatever the coded size.

use std::hint::black_box;

use bmux_cpu_dispatch::testing::report_header;

use crate::png::Compression;
use crate::{Raster, decode, png};

/// A made-up landscape with film grain and hard edges, 1280 x 960 (see its README).
const PHOTO_JPEG: &[u8] = include_bytes!("bench/photo.jpg");
const PHOTO_WEBP: &[u8] = include_bytes!("bench/photo.webp");
const MAX_ALLOC: u64 = 1 << 30;

fn decoded(bytes: &[u8]) -> Raster {
    decode(bytes, u32::MAX, u32::MAX, MAX_ALLOC).unwrap()
}

/// Whether `BENCH_FILTER` is unset or part of `label`.
fn wanted(label: &str) -> bool {
    std::env::var("BENCH_FILTER").map_or(true, |filter| label.contains(&filter))
}

/// Time `work` if it is [`wanted`], or only do it `BENCH_RUNS` times, to count cycles with
/// `perf stat`.
fn report_throughput(label: &str, bytes: usize, mut work: impl FnMut()) {
    if !wanted(label) {
        return;
    }
    if let Ok(runs) = std::env::var("BENCH_RUNS") {
        for _ in 0..runs.parse().expect("a number of runs") {
            work();
        }
    } else {
        bmux_cpu_dispatch::testing::report_throughput(label, bytes, work);
    }
}

fn bench_decode(label: &str, bytes: &[u8]) {
    report_throughput(label, decoded(bytes).rgba.len(), || {
        black_box(decoded(black_box(bytes)));
    });
}

#[test]
#[ignore = "benchmark"]
fn bench_kernels() {
    report_header();
    let photo = decoded(PHOTO_JPEG);
    assert_eq!((photo.width, photo.height), (1280, 960));
    let layout = png::Layout {
        color: png::ColorType::Rgba,
        sixteen_bit: false,
    };
    let mut images = png::bench::corpus();
    images.truncate(2);
    images.push(("landscape", photo.width, photo.height, photo.rgba.clone()));
    for (name, width, height, rgba) in &images {
        for (setting, compression) in [
            ("fast", Compression::Fast),
            ("balanced", Compression::Balanced),
        ] {
            let encode = || png::encode(*width, *height, layout, rgba, compression).unwrap();
            let label = format!("PNG encode {setting}, {name} {width}x{height}");
            report_throughput(&label, rgba.len(), || {
                black_box(encode());
            });
            let label = format!("PNG decode ({setting}), {name} {width}x{height}");
            if wanted(&label) {
                bench_decode(&label, &encode());
            }
        }
    }
    let mut seed = 0x1234_5678_u32;
    let filtered: Vec<u8> = (0..12 << 10)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed.to_le_bytes()[0] & 7
        })
        .collect();
    for (name, bpp) in [("RGB", 3), ("RGBA", 4)] {
        for (filter, kind) in [(1, "Sub"), (2, "Up"), (3, "Average"), (4, "Paeth")] {
            let (mut prev, mut row) = (filtered.clone(), filtered.clone());
            report_throughput(
                &format!("PNG unfilter {kind} {name}, 1024 rows of 12 KiB"),
                filtered.len() << 10,
                || {
                    for _ in 0..1024 {
                        png::filter::unfilter(filter, bpp, &filtered, &prev, &mut row).unwrap();
                        std::mem::swap(&mut prev, &mut row);
                    }
                },
            );
        }
    }
    bench_decode("JPEG decode 4:2:0, landscape 1280x960", PHOTO_JPEG);
    bench_decode("WebP lossy decode, landscape 1280x960", PHOTO_WEBP);

    let (width, height) = (3840, 2160);
    let source = crate::transforms::nearest(&photo, width, height, false, || Ok(())).unwrap();
    report_throughput(
        "Lanczos3 3840x2160 to 960x540 (source bytes)",
        source.rgba.len(),
        || {
            black_box(crate::transforms::lanczos3(&source, 960, 540, || false).unwrap());
        },
    );

    #[cfg(feature = "vector")]
    bench_vector();

    let bytes: Vec<u8> = source.rgba.iter().copied().cycle().take(16 << 20).collect();
    report_throughput("CRC-32, 16 MiB", bytes.len(), || {
        black_box(switchy_deflate::crc32(black_box(&bytes)));
    });
    report_throughput("Adler-32, 16 MiB", bytes.len(), || {
        black_box(switchy_deflate::adler32(black_box(&bytes)));
    });
}

/// Filling paths: the shapes of a page or chart, and small text.
#[cfg(feature = "vector")]
fn bench_vector() {
    use crate::path::composite::{BlendMode, Paint, Pixmap, fill_mask, fill_path};
    use crate::path::{
        FillRule, Gradient, GradientShape, GradientStop, Path, PathSink, Point, Spread, Transform,
        rasterize,
    };

    const SIDE: f32 = 1000.;
    let circle = |radius: f32| {
        let (r, k) = (radius, radius * 0.552_284_8);
        let mut path = Path::new();
        path.move_to(r, 0.);
        path.curve_to(r, k, k, r, 0., r);
        path.curve_to(-k, r, -r, k, -r, 0.);
        path.curve_to(-r, -k, -k, -r, 0., -r);
        path.curve_to(k, -r, r, -k, r, 0.);
        path.close();
        path
    };
    let center = Transform::translate(SIDE / 2., SIDE / 2.);
    let big = circle(SIDE / 2. - 3.);
    let mut canvas = Pixmap::new(SIDE as usize, SIDE as usize);
    canvas.data.fill(200);
    let bytes = canvas.data.len();
    report_throughput("path coverage, circle 1000x1000", bytes, || {
        black_box(rasterize(&big, &center, FillRule::NonZero));
    });
    let mask = rasterize(&big, &center, FillRule::NonZero);
    let stops = [(0., [1., 0.2, 0., 1.]), (1., [0., 0.3, 1., 0.5])]
        .map(|(offset, color)| GradientStop { offset, color });
    let gradient =
        |shape| Gradient::new(shape, &stops, Spread::Pad, &Transform::IDENTITY).expect("stops");
    let linear = gradient(GradientShape::Linear {
        start: Point::new(100., 50.),
        end: Point::new(800., 900.),
    });
    let radial = gradient(GradientShape::Radial {
        start: Point::new(400., 450.),
        start_radius: 10.,
        end: Point::new(500., 500.),
        end_radius: 480.,
    });
    let color = Paint::Solid([90, 20, 10, 128]);
    for (label, paint, mode) in [
        ("fill solid", color, BlendMode::SourceOver),
        ("fill multiply", color, BlendMode::Multiply),
        ("fill luminosity", color, BlendMode::Luminosity),
        (
            "fill linear gradient",
            Paint::Gradient(&linear),
            BlendMode::SourceOver,
        ),
        (
            "fill radial gradient",
            Paint::Gradient(&radial),
            BlendMode::SourceOver,
        ),
    ] {
        report_throughput(&format!("{label}, circle 1000x1000"), bytes, || {
            fill_mask(&mut canvas, &mask, paint, mode, None);
        });
    }
    let mode = BlendMode::SourceOver;
    let small = circle(5.);
    report_throughput("fill path, 2000 circles 10x10", 2000 * 400, || {
        for i in 0..2000 {
            let at = |step: i32| (i * step % 980 + 10) as f32 + 0.3;
            let place = Transform::translate(at(37), at(61));
            fill_path(
                &mut canvas,
                &small,
                &place,
                FillRule::NonZero,
                color,
                mode,
                None,
            );
        }
    });
}
