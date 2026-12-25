//! Encoder throughput and size on representative images (`cargo test --release -p
//! bmux_raster -- --ignored bench --nocapture`).

use super::*;

/// Deterministic test images: a noisy photo-like gradient, a flat UI-like page and a chart.
pub(crate) fn corpus() -> Vec<(&'static str, u32, u32, Vec<u8>)> {
    let mut images = Vec::new();
    let (w, h) = (1024_u32, 768_u32);
    let mut seed = 0x1234_5678_u32;
    let mut photo = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let noise = (seed & 15) as u8;
            photo.extend_from_slice(&[
                ((x * 255 / w) as u8).wrapping_add(noise),
                ((y * 255 / h) as u8).wrapping_add(noise / 2),
                (((x + y) * 127 / (w + h)) as u8).wrapping_add(noise / 3),
                255,
            ]);
        }
    }
    images.push(("photo", w, h, photo));
    let mut ui = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let pixel = if y < 48 {
                [32, 33, 36, 255]
            } else if x < 200 {
                [245, 245, 245, 255]
            } else if (y / 18) % 3 != 2 && (x / 7 + y / 18) % 5 != 0 && x < 900 && (y % 18) > 4 {
                [20, 20, 20, 255]
            } else {
                [255, 255, 255, 255]
            };
            ui.extend_from_slice(&pixel);
        }
    }
    images.push(("ui", w, h, ui));
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for (name, path) in [
        ("chart", "canvas/tests/fixtures/vello/chartjs.png"),
        (
            "resvg",
            "svg/tests/resvg/tests/painting/image-rendering/high-quality.png",
        ),
    ] {
        if let Ok(bytes) = std::fs::read(root.join(path)) {
            let raster = decode_png(&bytes, u32::MAX, u32::MAX, 1 << 30, || false).unwrap();
            images.push((name, raster.width, raster.height, raster.rgba));
        }
    }
    images
}

fn time(mut f: impl FnMut() -> usize) -> (f64, usize) {
    // The fastest of several runs: the least disturbed by other work on the machine.
    let mut size = 0;
    let mut best = f64::MAX;
    let start = std::time::Instant::now();
    let mut runs = 0;
    while runs < 5 || start.elapsed().as_millis() < 400 {
        let run = std::time::Instant::now();
        size = f();
        best = best.min(run.elapsed().as_secs_f64() * 1000.);
        runs += 1;
    }
    (best, size)
}

#[test]
#[ignore = "benchmark"]
fn bench_encoders() {
    let layout = Layout {
        color: ColorType::Rgba,
        sixteen_bit: false,
    };
    for (name, w, h, rgba) in corpus() {
        let (fast_ms, fast) = time(|| {
            encode(w, h, layout, &rgba, Compression::Fast)
                .unwrap()
                .len()
        });
        let (reduced_ms, reduced) = time(|| {
            encode_rgba8_reduced(w, h, &rgba, Compression::Fast)
                .unwrap()
                .len()
        });
        let (balanced_ms, balanced) = time(|| {
            encode(w, h, layout, &rgba, Compression::Balanced)
                .unwrap()
                .len()
        });
        println!(
            "{name:6} {w}x{h}: fast {fast_ms:7.2} ms {fast:8} B | reduced fast {reduced_ms:7.2} ms {reduced:8} B | balanced {balanced_ms:7.2} ms {balanced:8} B"
        );
    }
}
