//! What sub-cell strokes cost: many short strokes on a viewport-sized raster, the work a large
//! connector drawing does every frame when zoomed far out.
//!
//! Run with `cargo test -p bmux_tui --release --lib subcell::bench -- --ignored --nocapture`.
//! A 200 x 60 Braille raster takes 60,000 short straight strokes (each up to 12 dots long, some
//! crossing the raster's edge) in four inks of three priorities, under each line clipping, then
//! 6,000 short S-curves ([`SubcellRaster::cubic`]). Each reports the median and fastest of several timed
//! batches and a digest of the finished raster, which must not change with an optimisation.

use std::hint::black_box;
use std::time::{Duration, Instant};

use super::{SubcellInk, SubcellLineClip, SubcellMode, SubcellRaster};
use crate::style::{Color, Style};

const WIDTH: u16 = 200;
const HEIGHT: u16 = 60;
const LINES: usize = 60_000;
const CURVES: usize = 6_000;
/// Timed batches per case; the median and fastest are reported.
const BATCHES: usize = 31;

/// A seeded xorshift generator (the strokes must not vary between runs).
struct Rng(u64);

impl Rng {
    /// A coordinate in `0..range`, in sixteenths of a dot.
    fn coordinate(&mut self, range: f64) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        // Sixteenths of a few hundred dots convert exactly.
        #[allow(clippy::cast_precision_loss)]
        let unit = (self.0 % 65_536) as f64 / 65_536.0;
        (unit * range * 16.0).floor() / 16.0
    }
}

/// The four inks strokes cycle through.
fn inks() -> [SubcellInk; 4] {
    [
        SubcellInk::new(Style::new().fg(Color::Rgb(86, 90, 110))).priority(1),
        SubcellInk::new(Style::new().fg(Color::Rgb(90, 160, 230))).priority(4),
        SubcellInk::new(Style::new().fg(Color::Rgb(86, 90, 110))).priority(1),
        SubcellInk::new(Style::new().fg(Color::Rgb(130, 170, 250))).priority(9),
    ]
}

/// `count` short segments starting anywhere on the raster grown by four dots.
fn segments(count: usize, seed: u64) -> Vec<((f64, f64), (f64, f64))> {
    let mut rng = Rng(seed);
    let (w, h) = (f64::from(WIDTH) * 2.0, f64::from(HEIGHT) * 4.0);
    (0..count)
        .map(|_| {
            let a = (rng.coordinate(w + 8.0) - 4.0, rng.coordinate(h + 8.0) - 4.0);
            let b = (
                a.0 + rng.coordinate(24.0) - 12.0,
                a.1 + rng.coordinate(24.0) - 12.0,
            );
            (a, b)
        })
        .collect()
}

/// FNV-1a over every cell's dots and ink.
fn digest(raster: &SubcellRaster) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut feed = |text: &str| {
        for byte in text.bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    for y in 0..raster.height() {
        for x in 0..raster.width() {
            feed(&format!("{}:{:?};", raster.mask(x, y), raster.ink(x, y)));
        }
    }
    hash
}

/// The median and fastest of `BATCHES` timed runs of `draw` on a cleared raster, and the raster's digest.
fn measure(
    raster: &mut SubcellRaster,
    mut draw: impl FnMut(&mut SubcellRaster),
) -> (Duration, Duration, u64) {
    let mut times = Vec::with_capacity(BATCHES);
    for _ in 0..=BATCHES {
        raster.clear();
        let started = Instant::now();
        draw(black_box(&mut *raster));
        times.push(started.elapsed());
    }
    // The first batch warms up.
    times.remove(0);
    times.sort_unstable();
    (times[BATCHES / 2], times[0], digest(raster))
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn stroke_metrics() {
    let inks = inks();
    let lines = segments(LINES, 0x9e37_79b9_7f4a_7c15);
    for clip in [SubcellLineClip::Parametric, SubcellLineClip::Snapped] {
        let mut raster = SubcellRaster::new(WIDTH, HEIGHT, SubcellMode::Braille).line_clip(clip);
        let (median, best, digest) = measure(&mut raster, |raster| {
            for (k, &(a, b)) in lines.iter().enumerate() {
                raster.line(a, b, inks[k % inks.len()]);
            }
        });
        println!(
            "stroke/line/{clip:?}: {LINES} strokes, median {:.3} ms, best {:.3} ms, \
             digest {digest:016x}",
            median.as_secs_f64() * 1e3,
            best.as_secs_f64() * 1e3,
        );
    }
    let curves = segments(CURVES, 0x2545_f491_4f6c_dd1d);
    let mut raster = SubcellRaster::new(WIDTH, HEIGHT, SubcellMode::Braille)
        .line_clip(SubcellLineClip::Parametric);
    let (median, best, digest) = measure(&mut raster, |raster| {
        for (k, &(a, b)) in curves.iter().enumerate() {
            let dx = (b.0 - a.0) * 0.5;
            raster.cubic(
                [a, (a.0 + dx, a.1), (b.0 - dx, b.1), b],
                inks[k % inks.len()],
            );
        }
    });
    println!(
        "stroke/cubic/Parametric: {CURVES} curves, median {:.3} ms, best {:.3} ms, \
         digest {digest:016x}",
        median.as_secs_f64() * 1e3,
        best.as_secs_f64() * 1e3,
    );
}
