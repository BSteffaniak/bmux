//! Codec-only benchmark: a synthetic terminal animation (lines typed and
//! scrolled, anti-aliased glyphs in four colours) encoded the old way (every
//! frame full-screen with its own NeuQuant palette) and with
//! `AnimationEncoder` (changed rectangles, exact palettes), with and without
//! damage rectangles, then decoded through `Compositor`. Timings are printed,
//! never asserted.
//!
//! `cargo run --release -p bmux_raster --features gif --example gif_codec_benchmark [FRAMES]`

#[path = "../tests/gif_oracle/cases.rs"]
#[allow(dead_code)]
mod cases;

use bmux_raster::gif::{
    AnimationEncoder, AnimationOptions, Compositor, DEFAULT_MEMORY_LIMIT, Encoder, IndexedFrame,
    Rect, Repeat,
};
use cases::{Canvas, Rng};
use std::time::Instant;

const COLS: usize = 213;
const ROWS: usize = 85;
const INKS: [[u8; 4]; 4] = [
    [230, 230, 230, 255],
    [80, 220, 120, 255],
    [90, 140, 250, 255],
    [250, 90, 80, 255],
];
const PAPER: [u8; 4] = [24, 24, 32, 255];

/// Frames of a terminal session, generated one at a time.
struct Session {
    rng: Rng,
    lines: Vec<Vec<(u64, usize)>>,
    previous: Option<Vec<Vec<(u64, usize)>>>,
    canvas: Canvas,
}

impl Session {
    fn new() -> Self {
        Self {
            rng: Rng(0x0bad_cafe),
            lines: vec![Vec::new(); ROWS],
            previous: None,
            canvas: Canvas::new(
                u16::try_from(COLS * 6).unwrap(),
                u16::try_from(ROWS * 9).unwrap(),
                PAPER,
            ),
        }
    }

    /// The next frame and the rows it changed.
    fn next(&mut self) -> (&[u8], Vec<Rect>) {
        let last = ROWS - 1;
        if self.lines[last].len() >= COLS || self.rng.below(3) == 0 {
            self.lines.remove(0);
            self.lines.push(Vec::new());
        }
        for _ in 0..1 + self.rng.below(12) {
            if self.lines[last].len() < COLS {
                let ink = usize::try_from(self.rng.below(4)).unwrap();
                let glyph = self.rng.next();
                self.lines[last].push((glyph, ink));
            }
        }
        let width = self.canvas.width;
        let mut damage = Vec::new();
        for row in 0..ROWS {
            if self
                .previous
                .as_ref()
                .is_some_and(|previous| previous[row] == self.lines[row])
            {
                continue;
            }
            let band = Rect::new(0, u16::try_from(row * 9).unwrap(), width, 9);
            self.canvas.fill(band, PAPER);
            for (col, &(glyph, ink)) in self.lines[row].iter().enumerate() {
                self.canvas.glyph(col, row, glyph, INKS[ink], PAPER);
            }
            damage.push(band);
        }
        self.previous = Some(self.lines.clone());
        (&self.canvas.rgba, damage)
    }
}

fn report(name: &str, frames: usize, started: Instant, bytes: usize) {
    let seconds = started.elapsed().as_secs_f64();
    println!(
        "{name:<34} {frames} frames  {:>9.3} s  {:>8.2} ms/frame  {:>11} bytes",
        seconds,
        seconds * 1000.0 / frames as f64,
        bytes
    );
}

fn main() {
    let frames: usize = std::env::args()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(360);
    let (width, height) = (
        u16::try_from(COLS * 6).unwrap(),
        u16::try_from(ROWS * 9).unwrap(),
    );
    println!("{width}x{height}, {frames} frames at 24 fps");

    // Drawing the frames alone, included in every timing below.
    let mut session = Session::new();
    let started = Instant::now();
    for _ in 0..frames {
        std::hint::black_box(session.next());
    }
    report("frame generation only", frames, started, 0);

    // The encoder the export used before: full frames, a palette each.
    let mut session = Session::new();
    let started = Instant::now();
    let mut encoder = Encoder::new(Vec::new(), width, height, &[]).unwrap();
    encoder.set_repeat(Repeat::Infinite).unwrap();
    let mut pixels = Vec::new();
    for _ in 0..frames {
        pixels.clear();
        pixels.extend_from_slice(session.next().0);
        let mut frame = IndexedFrame::from_rgba(width, height, &mut pixels, 10).unwrap();
        frame.info.delay = 4;
        encoder.write_frame(&frame).unwrap();
    }
    let old = encoder.finish().unwrap();
    report(
        "full frames, NeuQuant per frame",
        frames,
        started,
        old.len(),
    );

    for (name, damage, min_keep_run) in [
        ("AnimationEncoder, keep runs >= 1", false, 1),
        ("AnimationEncoder, keep runs >= 4", false, 4),
        ("AnimationEncoder, keep runs >= 8", false, 8),
        ("AnimationEncoder, keep runs >= 16", false, 16),
        ("AnimationEncoder, keep runs >= 64", false, 64),
        ("AnimationEncoder + damage (default)", true, 8),
    ] {
        let mut session = Session::new();
        let started = Instant::now();
        let options = AnimationOptions {
            min_keep_run,
            ..AnimationOptions::default()
        };
        let mut encoder = AnimationEncoder::new(Vec::new(), width, height, options).unwrap();
        for _ in 0..frames {
            let (rgba, rects) = session.next();
            if damage {
                encoder.add_frame_with_damage(rgba, 4, &rects).unwrap();
            } else {
                encoder.add_frame(rgba, 4).unwrap();
            }
        }
        let gif = encoder.finish().unwrap();
        report(name, frames, started, gif.len());
        if damage {
            let started = Instant::now();
            let mut compositor = Compositor::new(&gif, DEFAULT_MEMORY_LIMIT).unwrap();
            let mut count = 0;
            while compositor.next_frame().unwrap().is_some() {
                count += 1;
            }
            report("Compositor (decode)", count, started, gif.len());
        }
    }
}
