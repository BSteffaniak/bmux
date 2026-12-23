//! How sixel encoders do on pictures: the error of what a terminal would show, the time and the
//! bytes, and how many still pixels change colour from one picture to the next.
//!
//! `cargo run --release -p bmux_image --features sixel --example sixel_quality -- [--out DIR] FILE...`
//!
//! The files are the frames of one animation, in order; `gradient` stands for a made one. With `--out`, the last picture is also
//! written as each encoder leaves it, as PNG.

use std::time::{Duration, Instant};

use bmux_image::codec::sixel::{self, SixelPalette};
use bmux_image::{PixelBuffer, PixelFormat, SixelDither, SixelOptions};

/// The body, and how long its palette took of the time.
type Encode = Box<dyn FnMut(&PixelBuffer) -> (Vec<u8>, Duration)>;

/// Encodes frame after frame, each with the palette of the one before.
fn animated(options: SixelOptions) -> Encode {
    let mut last: Option<SixelPalette> = None;
    Box::new(move |pixels| {
        let start = Instant::now();
        let earlier: Vec<_> = last.iter().collect();
        let palette = SixelPalette::choose(pixels, &options, &earlier, || false)
            .expect("not cancelled")
            .expect("a picture");
        let choosing = start.elapsed();
        let body = sixel::encode_with(pixels, &palette, &options, || false)
            .expect("not cancelled")
            .expect("a picture");
        last = Some(palette);
        (body, choosing)
    })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut out = None;
    let mut frames = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--out" {
            out = args.next();
            continue;
        }
        if arg == "gradient" {
            // The picture of the render benchmark's `image/sixel` scenarios.
            let data = (0..320 * 320_u32)
                .flat_map(|at| {
                    let (x, y) = (at % 320, at / 320);
                    [x, y, x + y, 255].map(|level| level.to_le_bytes()[0])
                })
                .collect();
            frames.push(PixelBuffer {
                width: 320,
                height: 320,
                format: PixelFormat::Rgba8,
                data,
            });
            continue;
        }
        let image = bmux_raster::decode(&std::fs::read(&arg)?, 8192, 8192, 256 * 1024 * 1024)?;
        frames.push(PixelBuffer {
            width: image.width,
            height: image.height,
            format: PixelFormat::Rgba8,
            data: image.rgba,
        });
    }
    let options = SixelOptions::default();
    let encoders: Vec<(&str, Encode)> = vec![
        (
            "fixed",
            Box::new(|pixels| (sixel::encode(pixels).expect("a picture"), Duration::ZERO)),
        ),
        ("adaptive", animated(options)),
        (
            "adaptive, each alone",
            Box::new(move |pixels| {
                let body = sixel::encode_adaptive(pixels, &options, || false)
                    .expect("not cancelled")
                    .expect("a picture");
                (body, Duration::ZERO)
            }),
        ),
        ("ordered", animated(options.dither(SixelDither::Ordered))),
        (
            "error diffusion",
            animated(options.dither(SixelDither::ErrorDiffusion)),
        ),
        ("adaptive, 256", animated(options.approximated(256))),
        ("adaptive, 64", animated(options.approximated(64))),
        ("adaptive, 16", animated(options.approximated(16))),
    ];
    println!(
        "| encoder | ms, median / worst | of that, the palette | KiB a frame | PSNR, dB | worst channel | still pixels changed |"
    );
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    for (name, mut encode) in encoders {
        let mut choosing = Vec::new();
        let (mut times, mut bytes, mut squares, mut worst) = (Vec::new(), 0, 0_u64, 0);
        let (mut still, mut changed) = (0_u64, 0_u64);
        let mut last: Option<(&PixelBuffer, PixelBuffer)> = None;
        for frame in &frames {
            let start = Instant::now();
            let (body, palette) = encode(frame);
            times.push(start.elapsed());
            choosing.push(palette);
            bytes += body.len();
            let shown = sixel::decode(&body).ok_or("not decoded")?;
            for (a, b) in frame.data.iter().zip(&shown.data) {
                let error = a.abs_diff(*b);
                squares += u64::from(error).pow(2);
                worst = worst.max(error);
            }
            if let Some((source, before)) = &last {
                let pixels = |pixels: &PixelBuffer| pixels.data.as_chunks::<4>().0.to_vec();
                let sources = pixels(source).into_iter().zip(pixels(frame));
                let outputs = pixels(before).into_iter().zip(pixels(&shown));
                for ((a, b), (x, y)) in sources.zip(outputs) {
                    still += u64::from(a == b);
                    changed += u64::from(a == b && x != y);
                }
            }
            last = Some((frame, shown));
        }
        times.sort_unstable();
        choosing.sort_unstable();
        let samples = frames
            .iter()
            .map(|frame| frame.data.len() / 4 * 3)
            .sum::<usize>();
        #[allow(clippy::cast_precision_loss)] // Figures to read.
        let (psnr, kib, share) = (
            10.0 * (255.0 * 255.0 * samples as f64 / squares.max(1) as f64).log10(),
            bytes as f64 / 1024.0 / frames.len() as f64,
            changed as f64 * 100.0 / still.max(1) as f64,
        );
        let ms = |time: std::time::Duration| time.as_secs_f64() * 1000.0;
        println!(
            "| {name} | {:.1} / {:.1} | {:.1} | {kib:.1} | {psnr:.1} | {worst} | {share:.2}% |",
            ms(times[times.len() / 2]),
            ms(times[times.len() - 1]),
            ms(choosing[choosing.len() / 2]),
        );
        if let (Some(dir), Some((_, shown))) = (&out, last) {
            let png = bmux_raster::encode_png(shown.width, shown.height, 4, &shown.data)?;
            let name = name.replace([' ', ','], "-");
            std::fs::write(format!("{dir}/{name}.png"), png)?;
        }
    }
    Ok(())
}
