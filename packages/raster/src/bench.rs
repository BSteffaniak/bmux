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

/// Time `work` if it is [`wanted`].
fn report_throughput(label: &str, bytes: usize, work: impl FnMut()) {
    if wanted(label) {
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

    let bytes: Vec<u8> = source.rgba.iter().copied().cycle().take(16 << 20).collect();
    report_throughput("CRC-32, 16 MiB", bytes.len(), || {
        black_box(switchy_deflate::crc32(black_box(&bytes)));
    });
    report_throughput("Adler-32, 16 MiB", bytes.len(), || {
        black_box(switchy_deflate::adler32(black_box(&bytes)));
    });
}
