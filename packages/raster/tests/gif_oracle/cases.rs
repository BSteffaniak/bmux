//! Deterministic RGBA animations for the GIF animation encoder's oracle: the
//! integration test (`tests/gif_oracle.rs`) and the fixture generator
//! (`examples/gif_oracle.rs`) both build them from here.
//!
//! Every case stays on the exact-palette path (each frame draws at most 255
//! colours), so any correct decoder must reproduce the source frames exactly.

use bmux_raster::gif::{AnimationOptions, PaletteMode, Rect, Repeat};

/// How a frame's timing is given.
#[derive(Clone, Copy, Debug)]
pub enum Timing {
    /// `add_frame` / `add_frame_with_damage` with this delay.
    Delay(u16),
    /// `add_frame_at` at this time.
    At(u64),
}

/// One source frame.
pub struct SourceFrame {
    pub rgba: Vec<u8>,
    pub timing: Timing,
    /// Rectangles promised to hold every change from the previous frame.
    pub damage: Option<Vec<Rect>>,
}

pub struct Case {
    pub name: &'static str,
    pub width: u16,
    pub height: u16,
    pub options: AnimationOptions,
    pub frames: Vec<SourceFrame>,
    /// The end time for `finish_at` (timeline cases).
    pub end: Option<u64>,
}

/// A deterministic xorshift stream.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }
}

/// An RGBA canvas with simple drawing.
#[derive(Clone)]
pub struct Canvas {
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

impl Canvas {
    pub fn new(width: u16, height: u16, fill: [u8; 4]) -> Self {
        Self {
            width,
            height,
            rgba: fill.repeat(usize::from(width) * usize::from(height)),
        }
    }

    pub fn set(&mut self, x: usize, y: usize, color: [u8; 4]) {
        if x < usize::from(self.width) && y < usize::from(self.height) {
            let at = (y * usize::from(self.width) + x) * 4;
            self.rgba[at..at + 4].copy_from_slice(&color);
        }
    }

    pub fn fill(&mut self, rect: Rect, color: [u8; 4]) {
        for y in rect.top..rect.top.saturating_add(rect.height) {
            for x in rect.left..rect.left.saturating_add(rect.width) {
                self.set(usize::from(x), usize::from(y), color);
            }
        }
    }

    /// A 5x7 "glyph" of anti-aliased-looking cells at cell (col, row) of 6x9 cells.
    pub fn glyph(&mut self, col: usize, row: usize, seed: u64, ink: [u8; 4], paper: [u8; 4]) {
        let mut rng = Rng(seed | 1);
        for y in 0..9 {
            for x in 0..6 {
                let level = if x == 5 || y >= 7 { 0 } else { rng.below(5) };
                // Four blend levels between paper and ink: an AA ramp.
                let mix = |a: u8, b: u8| -> u8 {
                    let level = u16::try_from(level).unwrap();
                    u8::try_from((u16::from(a) * (4 - level) + u16::from(b) * level) / 4).unwrap()
                };
                let color = [
                    mix(paper[0], ink[0]),
                    mix(paper[1], ink[1]),
                    mix(paper[2], ink[2]),
                    0xff,
                ];
                self.set(col * 6 + x, row * 9 + y, color);
            }
        }
    }
}

const INKS: [[u8; 4]; 4] = [
    [230, 230, 230, 255],
    [80, 220, 120, 255],
    [90, 140, 250, 255],
    [250, 90, 80, 255],
];
const PAPER: [u8; 4] = [24, 24, 32, 255];

fn delays(frames: Vec<Vec<u8>>, delay: u16) -> Vec<SourceFrame> {
    frames
        .into_iter()
        .map(|rgba| SourceFrame {
            rgba,
            timing: Timing::Delay(delay),
            damage: None,
        })
        .collect()
}

/// A terminal of `cols` x `rows` 6x9 cells: lines typed and scrolled.
fn terminal(cols: usize, rows: usize, steps: usize, seed: u64) -> Vec<(Vec<u8>, Vec<Rect>)> {
    let width = u16::try_from(cols * 6).unwrap();
    let height = u16::try_from(rows * 9).unwrap();
    let mut rng = Rng(seed);
    let mut lines: Vec<Vec<(u64, usize)>> = vec![Vec::new(); rows];
    let mut frames = Vec::new();
    let mut previous: Option<Vec<Vec<(u64, usize)>>> = None;
    for _ in 0..steps {
        let last = rows - 1;
        if lines[last].len() >= cols || rng.below(4) == 0 {
            lines.remove(0);
            lines.push(Vec::new());
        }
        let typed = 1 + usize::try_from(rng.below(5)).unwrap();
        for _ in 0..typed {
            if lines[last].len() < cols {
                let ink = usize::try_from(rng.below(4)).unwrap();
                lines[last].push((rng.next(), ink));
            }
        }
        let mut canvas = Canvas::new(width, height, PAPER);
        for (row, line) in lines.iter().enumerate() {
            for (col, &(glyph, ink)) in line.iter().enumerate() {
                canvas.glyph(col, row, glyph, INKS[ink], PAPER);
            }
        }
        // Damage: every row whose cells changed.
        let damage = (0..rows)
            .filter(|&row| {
                previous
                    .as_ref()
                    .is_none_or(|previous| previous[row] != lines[row])
            })
            .map(|row| Rect::new(0, u16::try_from(row * 9).unwrap(), width, 9))
            .collect();
        previous = Some(lines.clone());
        frames.push((canvas.rgba, damage));
    }
    frames
}

/// Every case, in order.
#[allow(clippy::too_many_lines)] // One literal list of cases.
pub fn cases() -> Vec<Case> {
    let mut cases = Vec::new();

    let scroll = terminal(16, 6, 40, 7);
    cases.push(Case {
        name: "terminal-scroll",
        width: 96,
        height: 54,
        options: AnimationOptions::default(),
        frames: delays(scroll.iter().map(|(rgba, _)| rgba.clone()).collect(), 4),
        end: None,
    });
    cases.push(Case {
        name: "terminal-damage",
        width: 96,
        height: 54,
        options: AnimationOptions::default(),
        frames: scroll
            .iter()
            .map(|(rgba, damage)| SourceFrame {
                rgba: rgba.clone(),
                timing: Timing::Delay(5),
                damage: Some(damage.clone()),
            })
            .collect(),
        end: None,
    });
    cases.push(Case {
        name: "terminal-full-frames",
        width: 96,
        height: 54,
        options: AnimationOptions {
            deltas: false,
            ..AnimationOptions::default()
        },
        frames: delays(
            scroll
                .iter()
                .take(12)
                .map(|(rgba, _)| rgba.clone())
                .collect(),
            3,
        ),
        end: None,
    });

    // A blinking cursor: duplicates merge into longer delays, or stay as
    // frames that change nothing.
    let blink: Vec<Vec<u8>> = (0..12)
        .map(|step| {
            let mut canvas = Canvas::new(30, 18, PAPER);
            canvas.glyph(0, 0, 3, INKS[0], PAPER);
            if (step / 3) % 2 == 0 {
                canvas.fill(Rect::new(6, 0, 6, 9), INKS[1]);
            }
            canvas.rgba
        })
        .collect();
    cases.push(Case {
        name: "blink-merged",
        width: 30,
        height: 18,
        options: AnimationOptions::default(),
        frames: delays(blink.clone(), 10),
        end: None,
    });
    cases.push(Case {
        name: "blink-unmerged",
        width: 30,
        height: 18,
        options: AnimationOptions {
            merge_duplicates: false,
            repeat: Repeat::Finite(2),
            ..AnimationOptions::default()
        },
        frames: delays(blink, 10),
        end: None,
    });

    // Pixels turning transparent and back: the frame before clears its area.
    let mut rng = Rng(11);
    let holes: Vec<Vec<u8>> = (0..16)
        .map(|_| {
            let mut canvas = Canvas::new(40, 24, [200, 180, 40, 255]);
            for _ in 0..3 {
                let rect = Rect::new(
                    u16::try_from(rng.below(36)).unwrap(),
                    u16::try_from(rng.below(20)).unwrap(),
                    u16::try_from(1 + rng.below(12)).unwrap(),
                    u16::try_from(1 + rng.below(8)).unwrap(),
                );
                let color = match rng.below(3) {
                    0 => [0, 0, 0, 0],
                    1 => [10, 90, 200, 255],
                    _ => [255, 255, 255, 17],
                };
                canvas.fill(rect, color);
            }
            canvas.rgba
        })
        .collect();
    cases.push(Case {
        name: "transparency",
        width: 40,
        height: 24,
        options: AnimationOptions::default(),
        frames: delays(holes, 6),
        end: None,
    });

    // Long holds split across frames, one carrying a clearing disposal.
    let long = vec![
        Canvas::new(5, 4, [1, 2, 3, 255]).rgba,
        {
            let mut canvas = Canvas::new(5, 4, [1, 2, 3, 255]);
            canvas.fill(Rect::new(1, 1, 2, 2), [0, 0, 0, 0]);
            canvas.rgba
        },
        Canvas::new(5, 4, [9, 8, 7, 255]).rgba,
    ];
    cases.push(Case {
        name: "long-holds",
        width: 5,
        height: 4,
        options: AnimationOptions::default(),
        frames: long
            .into_iter()
            .zip([65_535_u64 * 2 + 1, 70_000, 3])
            .scan(0, |at, (rgba, delay)| {
                let start = *at;
                *at += delay;
                Some(SourceFrame {
                    rgba,
                    timing: Timing::At(start),
                    damage: None,
                })
            })
            .collect(),
        end: Some(65_535 * 2 + 1 + 70_000 + 3),
    });

    // A timeline with frames closer than a centisecond apart.
    let timeline = terminal(8, 3, 10, 3);
    cases.push(Case {
        name: "timeline",
        width: 48,
        height: 27,
        options: AnimationOptions::default(),
        frames: timeline
            .into_iter()
            .enumerate()
            .map(|(index, (rgba, _))| SourceFrame {
                rgba,
                timing: Timing::At(u64::try_from(index * index).unwrap() / 2),
                damage: None,
            })
            .collect(),
        end: Some(60),
    });

    // A fixed global palette covering every colour drawn.
    let mut palette = Vec::new();
    for color in INKS.iter().chain([&PAPER]) {
        for level in 0..=4_u16 {
            for channel in 0..3 {
                let mix = (u16::from(PAPER[channel]) * (4 - level)
                    + u16::from(color[channel]) * level)
                    / 4;
                palette.push(u8::try_from(mix).unwrap());
            }
        }
    }
    cases.push(Case {
        name: "global-palette",
        width: 96,
        height: 54,
        options: AnimationOptions {
            palette: PaletteMode::Global {
                palette,
                dither: bmux_raster::gif::Dither::None,
            },
            ..AnimationOptions::default()
        },
        frames: delays(
            scroll
                .iter()
                .take(15)
                .map(|(rgba, _)| rgba.clone())
                .collect(),
            4,
        ),
        end: None,
    });

    // Exactly 256 colours in a frame that keeps nothing, then 255 that do.
    let mut full = Canvas::new(16, 16, [0, 0, 0, 255]);
    for y in 0..16 {
        for x in 0..16 {
            let value = u8::try_from(y * 16 + x).unwrap();
            full.set(x, y, [value, value ^ 0x5a, 255 - value, 255]);
        }
    }
    let mut most = full.clone();
    most.set(0, 0, [1, 1, 1, 255]);
    let mut changed = full.clone();
    for y in 0..16 {
        for x in 0..16 {
            if (x + y) % 2 == 0 {
                let value = u8::try_from(y * 16 + x).unwrap();
                changed.set(x, y, [value / 2, 7, value, 255]);
            }
        }
    }
    cases.push(Case {
        name: "palette-edges",
        width: 16,
        height: 16,
        options: AnimationOptions::default(),
        frames: delays(vec![full.rgba, most.rgba, changed.rgba], 2),
        end: None,
    });

    // Odd shapes: one pixel, one row, one column.
    for (name, width, height) in [("pixel", 1, 1), ("row", 255, 1), ("column", 1, 200)] {
        let mut rng = Rng(u64::from(width) * 31 + u64::from(height));
        let frames = (0..6)
            .map(|_| {
                let mut canvas = Canvas::new(width, height, PAPER);
                for _ in 0..3 {
                    let x = usize::try_from(rng.below(u64::from(width))).unwrap();
                    let y = usize::try_from(rng.below(u64::from(height))).unwrap();
                    canvas.set(x, y, INKS[usize::try_from(rng.below(4)).unwrap()]);
                }
                canvas.rgba
            })
            .collect();
        cases.push(Case {
            name,
            width,
            height,
            options: AnimationOptions::default(),
            frames: delays(frames, 7),
            end: None,
        });
    }
    cases
}
