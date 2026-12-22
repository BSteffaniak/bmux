//! Tests of the cell encodings: the fit against exhaustive search, every tier and number of
//! threads against each other, tags, palettes, dithering and holding.

use std::num::NonZeroUsize;
use std::sync::Arc;

use bmux_color::Rgb;
use bmux_color::ansi::XTERM_16;
use bmux_cpu_dispatch::testing::{assert_tiers_equal, for_each_tier};
use bmux_tui::geometry::Size;
use bmux_tui::style::Color;
use bmux_tui::text_width::display_width;

use super::encode::{CellPixels, Fit, Grid, fit_cells, resolve_row};
use super::frame::{pack, unpack};
use super::golden_tests::{Draw, scene};
use super::*;
use crate::world::{Camera, Vec3};

const CELLS: Size = Size::new(36, 12);

/// A small seeded generator (`SplitMix64`).
struct Seeded(u64);

impl Seeded {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn color(&mut self) -> u32 {
        let [red, green, blue, ..] = self.next().to_le_bytes();
        pack(Rgb::new(red, green, blue))
    }

    /// A cell's pixels: noise, a few colours, an extreme pair, or nearly one colour.
    fn cell(&mut self) -> CellPixels {
        let kind = self.next() % 4;
        let colors = [self.color(), self.color(), self.color()];
        std::array::from_fn(|_| match kind {
            0 => self.color(),
            1 => colors[usize::try_from(self.next() % 3).expect("small")],
            2 => [0xff00_0000, 0xffff_ffff][usize::from(self.next().is_multiple_of(2))],
            _ => {
                let near = u32::try_from(self.next() % 3).expect("small");
                0xff00_0000 | ((colors[0] & 0x007f_7f7f) + near)
            }
        })
    }
}

const FITTED: [CellEncoding; 4] = [
    CellEncoding::Quadrants,
    CellEncoding::Sextants,
    CellEncoding::Octants,
    CellEncoding::Braille,
];

fn pixels_of(encoding: CellEncoding) -> usize {
    encoding.density().map(usize::from).iter().product()
}

fn fits(encoding: CellEncoding, cells: &[CellPixels]) -> Vec<Fit> {
    let none = Fit {
        pattern: 0,
        foreground: 0,
        background: 0,
    };
    let mut fits = vec![none; cells.len()];
    fit_cells(encoding, cells, &mut fits);
    fits
}

/// The exact score of `pattern` over `pixels`, as a fraction: `|D|²` over `a · (K - a)`.
fn score(pixels: &[u32], pattern: usize) -> (i64, i64) {
    let count = i64::try_from(pixels.len()).expect("few");
    let inside = i64::from(pattern.count_ones());
    let square = (0..3)
        .map(|channel| {
            let value = |pixel: u32| i64::from(pixel.to_le_bytes()[channel]);
            let sum: i64 = pixels.iter().map(|&pixel| value(pixel)).sum();
            let difference: i64 = pixels
                .iter()
                .enumerate()
                .filter(|(bit, _)| pattern >> bit & 1 == 1)
                .map(|(_, &pixel)| value(pixel) * count - sum)
                .sum();
            difference * difference
        })
        .sum();
    (square, inside * (count - inside))
}

/// The summed squared error of showing `pixels` as `fit`.
fn error(pixels: &[u32], fit: &Fit) -> i64 {
    pixels
        .iter()
        .enumerate()
        .flat_map(|(bit, pixel)| {
            let shown = if fit.pattern >> bit & 1 == 1 {
                fit.foreground
            } else {
                fit.background
            };
            let (pixel, shown) = (pixel.to_le_bytes(), shown.to_le_bytes());
            (0..3).map(move |channel| {
                let delta = i64::from(pixel[channel]) - i64::from(shown[channel]);
                delta * delta
            })
        })
        .sum()
}

#[test]
fn the_fit_is_the_best_of_all_patterns() {
    let mut random = Seeded(1);
    let cells: Vec<CellPixels> = (0..3000).map(|_| random.cell()).collect();
    for encoding in FITTED {
        let count = pixels_of(encoding);
        for (cell, fit) in cells.iter().zip(fits(encoding, &cells)) {
            let pixels = &cell[..count];
            let patterns = 1..1_usize << (count - 1);
            // Fractions compared exactly: the greatest, and of equals the lowest pattern.
            let exact = patterns
                .clone()
                .map(|pattern| (score(pixels, pattern), pattern))
                .reduce(|best, next| {
                    let ((a, b), (c, d)) = (best.0, next.0);
                    if c * b > a * d { next } else { best }
                })
                .expect("some");
            if exact.0.0 == 0 {
                assert_eq!(fit.pattern, 0, "one colour");
                assert_eq!(fit.background, pixels[0]);
                continue;
            }
            let mask = (1_usize << count) - 1;
            let mut pattern = usize::from(fit.pattern);
            if pattern >> (count - 1) == 1 {
                assert_eq!(encoding, CellEncoding::Braille, "the last pixel is outside");
                pattern ^= mask;
            }
            if encoding == CellEncoding::Braille {
                assert!(
                    fit.pattern.count_ones() <= 4,
                    "the dots are the smaller side"
                );
            }
            // Eight pixels drop two bits of the score: at most that much worse.
            let (square, weight) = score(pixels, pattern);
            let ((best, over), _) = exact;
            if count == 8 {
                let slack = 4 * weight * over;
                assert!(square * over + slack > best * weight, "{pixels:x?} {fit:?}");
            } else {
                assert_eq!(pattern, exact.1, "{pixels:x?} {fit:?}");
            }
        }
    }
}

/// Every pattern of two colours is shown exactly.
#[test]
fn two_colours_are_kept() {
    let (ink, ground) = (pack(Rgb::new(250, 120, 3)), pack(Rgb::new(9, 40, 200)));
    for encoding in FITTED {
        let count = pixels_of(encoding);
        for pattern in 1..(1_usize << count) - 1 {
            let mut cell = CellPixels::default();
            for (bit, pixel) in cell[..count].iter_mut().enumerate() {
                *pixel = if pattern >> bit & 1 == 1 { ink } else { ground };
            }
            let fit = fits(encoding, &[cell])[0];
            assert_eq!(error(&cell[..count], &fit), 0, "{encoding:?} {pattern:b}");
        }
    }
}

#[test]
fn kernels_agree_on_every_tier() {
    let mut random = Seeded(2);
    let cells: Vec<CellPixels> = (0..500).map(|_| random.cell()).collect();
    for encoding in CellEncoding::ALL {
        assert_tiers_equal(
            |cells: &Vec<CellPixels>| fits(encoding, cells),
            [cells.clone()],
        );
        for samples in [[1, 1], [1, 2], [2, 2], [2, 4], [4, 4]] {
            let density = encoding.density().map(usize::from);
            let grid = Grid { density, samples };
            let [width, height] = grid.cell();
            let stride = width * 23;
            let from: Vec<u32> = (0..stride * height).map(|_| random.color()).collect();
            let resolve = |from: &Vec<u32>| {
                let mut out = vec![CellPixels::default(); 23];
                resolve_row(from, stride, grid, &mut out);
                out
            };
            assert_tiers_equal(resolve, [from.clone()]);
            // And they are the means.
            let count = u32::try_from(samples[0] * samples[1]).expect("few");
            for (column, cell) in resolve(&from).iter().enumerate() {
                for (index, &pixel) in cell[..grid.pixels()].iter().enumerate() {
                    let left = column * width + index % density[0] * samples[0];
                    let top = index / density[0] * samples[1];
                    let mut sums = [count / 2; 3];
                    for y in top..top + samples[1] {
                        for x in left..left + samples[0] {
                            let bytes = from[y * stride + x].to_le_bytes();
                            for (sum, byte) in sums.iter_mut().zip(bytes) {
                                *sum += u32::from(byte);
                            }
                        }
                    }
                    let [red, green, blue, alpha] = pixel.to_le_bytes();
                    let mean = sums.map(|sum| sum / count);
                    assert_eq!([red, green, blue].map(u32::from), mean);
                    assert_eq!(alpha, 255);
                }
            }
        }
    }
}

#[test]
fn glyphs_are_one_cell_wide_and_distinct() {
    for encoding in CellEncoding::ALL {
        let mut seen = std::collections::BTreeSet::new();
        for pattern in 0..1_u16 << pixels_of(encoding) {
            let pattern = u8::try_from(pattern).expect("eight pixels at most");
            let symbol = encoding.symbol(pattern);
            assert_eq!(display_width(symbol), 1, "{encoding:?} {pattern:b}");
            assert!(seen.insert(symbol), "{encoding:?} {pattern:b}: {symbol}");
        }
        assert_eq!(encoding.symbol(0), " ");
        let expected = if encoding == CellEncoding::Braille {
            "⣿"
        } else {
            "█"
        };
        assert_eq!(encoding.symbol(0xff), expected);
    }
    // The first pixel is the top left one, the second right of it.
    let [half, quadrant, sextant, octant, braille] =
        CellEncoding::ALL.map(|encoding| [encoding.symbol(1), encoding.symbol(2)]);
    assert_eq!(half, ["▀", "▄"]);
    assert_eq!(quadrant, ["▘", "▝"]);
    assert_eq!(sextant, ["🬀", "🬁"]);
    assert_eq!(octant, ["\u{1cea8}", "\u{1ceab}"]);
    assert_eq!(braille, ["⠁", "⠈"]);
}

fn recorded(seed: u64, density: [u16; 2]) -> Arc<SceneList> {
    let mut recorder = Recorder::new();
    scene(seed, CELLS, density).record(&mut recorder);
    recorder.finish()
}

/// Every encoding with a few samples to a pixel, palettes and dithers.
fn every_option() -> Vec<(CellOptions, [u16; 2])> {
    let xterm = Palette::Xterm256 { dither: false };
    let colors = [
        (Palette::TrueColor, Dither::None),
        (xterm, Dither::None),
        (Palette::Xterm256 { dither: true }, Dither::None),
        (xterm, Dither::ErrorDiffusion),
        (Palette::Ansi16, Dither::Ordered),
        (Palette::Ansi16, Dither::ErrorDiffusion),
    ];
    let mut all = Vec::new();
    for encoding in CellEncoding::ALL {
        for samples in [[1, 1], [2, 2], [2, 4]] {
            for (palette, dither) in colors {
                let paint = PaintOptions {
                    palette,
                    quantize: 4,
                };
                let options = CellOptions::new()
                    .encoding(encoding)
                    .paint(paint)
                    .dither(dither)
                    .hold(6);
                all.push((options, samples));
            }
        }
    }
    all
}

fn fold(hash: u64, frame: &CellFrame) -> u64 {
    let mut hash = hash;
    let size = frame.size();
    for y in 0..size.height {
        for x in 0..size.width {
            let cell = frame.cell(x, y).expect("a cell");
            let RasterCell {
                pattern,
                foreground,
                background,
                tags,
            } = cell;
            let text = format!("{pattern} {foreground:?} {background:?} {tags:?};");
            for byte in text.bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    hash
}

/// What the backend draws in tiles, on any number of threads and with any kernels, is what the
/// encoder makes of the whole picture; and it is what it was when this was written.
#[test]
fn cells_do_not_depend_on_threads_tiers_or_tiles() {
    let options = every_option();
    let mut digests = Vec::new();
    for (stream, (options, samples)) in options.into_iter().enumerate() {
        let stream = u32::try_from(stream).expect("few");
        let density = options.encoding.density();
        let spec = RenderSpec::new()
            .frame()
            .stream(stream)
            .samples(samples)
            .cells(options);
        // The second frame holds some of the first's cells.
        let scenes = [
            recorded(3, density),
            recorded(4, density),
            recorded(4, density),
        ];
        let mut hold = ColorHold::new(options.hold);
        let mut encoder = CellEncoder::new();
        let mut alone = CpuBackend::new().threads(NonZeroUsize::MIN);
        let expected: Vec<_> = scenes
            .iter()
            .map(|scene| {
                let drawn = alone.render(scene, &spec).expect("drawn");
                let frame = drawn.frame().expect("asked for");
                let (colors, tags) = pixels(frame);
                let mut cells = CellFrame::default();
                let hold = Some(&mut hold);
                encoder
                    .encode(
                        &DrawnView {
                            colors: &colors,
                            tags: &tags,
                            cells: CELLS,
                            samples,
                        },
                        &options,
                        hold,
                        &mut cells,
                    )
                    .expect("encoded");
                assert_eq!(**drawn.cells().expect("asked for"), cells, "{options:?}");
                cells
            })
            .collect();
        digests.push(expected.iter().fold(0xcbf2_9ce4_8422_2325, fold));
        let threads = NonZeroUsize::new(3).expect("some");
        for_each_tier(|tier| {
            let mut backend = CpuBackend::new().threads(threads).splitting_small_frames();
            for (scene, expected) in scenes.iter().zip(&expected) {
                let drawn = backend.render(scene, &spec).expect("drawn");
                let cells = drawn.cells().expect("asked for");
                assert_eq!(**cells, *expected, "{threads} {tier:?} {options:?}");
            }
        });
    }
    let digest = digests.iter().fold(0_u64, |hash, digest| {
        (hash.rotate_left(5) ^ digest).wrapping_mul(0x0100_0000_01b3)
    });
    assert_eq!(digest, 0x5fa7_06a2_b44d_2b6a, "{digest:#018x}");
}

fn pixels(frame: &FrameBuffer) -> (Vec<u32>, Vec<u32>) {
    let size = frame.pixels();
    (0..size.height)
        .flat_map(|y| (0..size.width).map(move |x| (x, y)))
        .map(|(x, y)| {
            let color = frame.pixel(x, y).expect("a pixel");
            (pack(color), frame.tag(x, y).expect("a pixel"))
        })
        .unzip()
}

/// Finer blocks are closer to the picture, and dithering closer still where colours are few.
#[test]
fn finer_encodings_and_dithering_come_closer() {
    let density = [2, 12];
    let mut encoder = CellEncoder::new();
    let mut cells = CellFrame::default();
    let mut totals = [0_i64; 4];
    // Rows of 12 samples divide into two, three and four; half blocks and quadrants do not
    // average by three, so the errors are of each encoding's own drawing.
    for seed in 0..8 {
        for (total, encoding) in totals.iter_mut().zip([
            CellEncoding::HalfBlocks,
            CellEncoding::Quadrants,
            CellEncoding::Sextants,
            CellEncoding::Octants,
        ]) {
            let frame = recorded(seed, density);
            let drawn = CpuBackend::new()
                .render(&frame, &RenderSpec::new().frame())
                .expect("drawn");
            let (colors, _) = pixels(drawn.frame().expect("asked for"));
            let own = encoding.density();
            // This encoding's pixels, averaged from the samples.
            let size = Size::new(CELLS.width * own[0], CELLS.height * own[1]);
            let (across, down) = (density[0] / own[0], density[1] / own[1]);
            let stride = usize::from(CELLS.width * density[0]);
            let block = |x: u16, y: u16| {
                let mut sums = [0_u32; 3];
                for row in y * down..(y + 1) * down {
                    for column in x * across..(x + 1) * across {
                        let color = colors[usize::from(row) * stride + usize::from(column)];
                        for (sum, byte) in sums.iter_mut().zip(color.to_le_bytes()) {
                            *sum += u32::from(byte);
                        }
                    }
                }
                let count = u32::from(across * down);
                let [red, green, blue] =
                    sums.map(|sum| u8::try_from((sum + count / 2) / count).expect("a mean"));
                pack(Rgb::new(red, green, blue))
            };
            let own_colors: Vec<u32> = (0..size.height)
                .flat_map(|y| (0..size.width).map(move |x| (x, y)))
                .map(|(x, y)| block(x, y))
                .collect();
            let tags = vec![0; own_colors.len()];
            let options = CellOptions::new().encoding(encoding);
            encoder
                .encode(
                    &DrawnView {
                        colors: &own_colors,
                        tags: &tags,
                        cells: CELLS,
                        samples: [1, 1],
                    },
                    &options,
                    None,
                    &mut cells,
                )
                .expect("encoded");
            *total += error_of(&cells, &colors, density);
        }
    }
    assert!(
        totals.is_sorted_by(|coarse, fine| coarse > fine),
        "{totals:?}"
    );
}

/// The squared error of `cells` against samples `colors` at `density`.
fn error_of(cells: &CellFrame, colors: &[u32], density: [u16; 2]) -> i64 {
    let size = cells.size();
    let [dx, dy] = cells.encoding().density();
    let mut total = 0;
    for y in 0..size.height * density[1] {
        for x in 0..size.width * density[0] {
            let cell = cells.cell(x / density[0], y / density[1]).expect("a cell");
            let bit = (y % density[1] * dy / density[1]) * dx + x % density[0] * dx / density[0];
            let shown = if cell.pattern >> bit & 1 == 1 {
                cell.foreground
            } else {
                cell.background
            };
            let Color::Rgb(red, green, blue) = shown else {
                panic!("true colour");
            };
            let index = usize::from(y) * usize::from(size.width * density[0]) + usize::from(x);
            let color = unpack(colors[index]);
            for (a, b) in [(red, color.r), (green, color.g), (blue, color.b)] {
                let delta = i64::from(a) - i64::from(b);
                total += delta * delta;
            }
        }
    }
    total
}

/// A cell's tags are those of the middle of its halves, and pointers find them.
#[test]
fn tags_come_from_the_middle_of_each_half() {
    for encoding in CellEncoding::ALL {
        for scale in [1, 2, 4] {
            let [columns, rows] = encoding.density();
            let (width, height) = (columns * scale, rows * scale);
            let cells = Size::new(3, 2);
            let size = Size::new(width * 3, height * 2);
            let count = u32::from(size.width) * u32::from(size.height);
            let colors = vec![0xff00_0000; count as usize];
            let tags: Vec<u32> = (0..count).collect();
            let mut out = CellFrame::default();
            CellEncoder::new()
                .encode(
                    &DrawnView {
                        colors: &colors,
                        tags: &tags,
                        cells,
                        samples: [scale; 2],
                    },
                    &CellOptions::new().encoding(encoding),
                    None,
                    &mut out,
                )
                .expect("encoded");
            for (x, y) in [(0, 0), (2, 1)] {
                let tag = |row: u16| {
                    let row = y * height + row;
                    u32::from(row) * u32::from(size.width) + u32::from(x * width + width / 2)
                };
                let expected = Some([tag(height / 4), tag(height * 3 / 4)]);
                assert_eq!(out.cell_tags(x, y), expected, "{encoding:?}");
            }
        }
    }
}

/// A flat colour between a palette's stays that colour on average, and never changes cells
/// that the palette shows exactly.
#[test]
fn dithering_keeps_the_mean() {
    let cells = Size::new(32, 16);
    let encode = |color: Rgb, palette: Palette, dither: Dither, encoding: CellEncoding| {
        let [columns, rows] = encoding.density();
        let size = Size::new(cells.width * columns, cells.height * rows);
        let count = usize::from(size.width) * usize::from(size.height);
        let mut out = CellFrame::default();
        let paint = PaintOptions {
            palette,
            quantize: 0,
        };
        let options = CellOptions::new()
            .encoding(encoding)
            .paint(paint)
            .dither(dither);
        CellEncoder::new()
            .encode(
                &DrawnView {
                    colors: &vec![pack(color); count],
                    tags: &vec![0; count],
                    cells,
                    samples: [1, 1],
                },
                &options,
                None,
                &mut out,
            )
            .expect("encoded");
        out
    };
    let shown = |color: Color| match color {
        Color::Indexed(index) => bmux_color::ansi::xterm_256(index),
        named => {
            let index = Color::ANSI_16.iter().position(|&ansi| ansi == named);
            XTERM_16[index.expect("one of the 16")]
        }
    };
    let mean = |frame: &CellFrame| {
        let mut sums = [0_i64; 3];
        for y in 0..cells.height {
            for x in 0..cells.width {
                let cell = frame.cell(x, y).expect("a cell");
                let inside = i64::from(cell.pattern.count_ones());
                let all = i64::try_from(pixels_of(frame.encoding())).expect("few");
                for (color, count) in [(cell.foreground, inside), (cell.background, all - inside)] {
                    let color = shown(color);
                    for (sum, value) in sums.iter_mut().zip([color.r, color.g, color.b]) {
                        *sum += i64::from(value) * count * 1000 / all;
                    }
                }
            }
        }
        sums.map(|sum| sum / 1000 / i64::from(cells.width * cells.height))
    };
    let xterm = Palette::Xterm256 { dither: false };
    let grey = Rgb::new(120, 120, 120);
    // Half blocks show each pixel's own colour, so nothing is lost to the fit.
    let half = CellEncoding::HalfBlocks;
    for (palette, within) in [(xterm, 6), (Palette::Ansi16, 12)] {
        for color in [grey, Rgb::new(150, 60, 110)] {
            let plain = mean(&encode(color, palette, Dither::None, half));
            let diffused = mean(&encode(color, palette, Dither::ErrorDiffusion, half));
            let far = |mean: [i64; 3]| {
                [color.r, color.g, color.b]
                    .into_iter()
                    .zip(mean)
                    .map(|(a, b)| (i64::from(a) - b).abs())
                    .max()
                    .expect("three")
            };
            assert!(
                far(diffused) <= within,
                "{palette:?} {color:?} {diffused:?}"
            );
            assert!(far(diffused) <= far(plain));
        }
    }
    // A colour of the palette's own.
    for encoding in CellEncoding::ALL {
        let frame = encode(
            Rgb::new(135, 95, 175),
            xterm,
            Dither::ErrorDiffusion,
            encoding,
        );
        let cell = frame.cell(9, 9).expect("a cell");
        assert_eq!((cell.pattern, cell.background), (0, Color::Indexed(97)));
    }
}

/// The terminal's own colours are what counts where they are known.
#[test]
fn the_terminals_own_colours_count() {
    let grey = Rgb::new(120, 120, 120);
    let mut ansi = XTERM_16;
    ansi[5] = grey;
    let paint = PaintOptions {
        palette: Palette::Ansi16,
        quantize: 0,
    };
    let options = CellOptions::new().paint(paint).ansi(Some(ansi));
    let mut out = CellFrame::default();
    CellEncoder::new()
        .encode(
            &DrawnView {
                colors: &[pack(grey); 2],
                tags: &[0; 2],
                cells: Size::new(1, 1),
                samples: [1, 1],
            },
            &options,
            None,
            &mut out,
        )
        .expect("encoded");
    assert_eq!(
        out.cell(0, 0).expect("a cell").background,
        Color::ANSI_16[5]
    );
}

#[test]
fn other_densities_and_samples_are_refused() {
    let submit = |density: [u16; 2], samples: [u16; 2], encoding: CellEncoding| {
        let spec = RenderSpec::new()
            .cells(CellOptions::new().encoding(encoding))
            .samples(samples);
        CpuBackend::new().submit(&recorded(1, density), &spec)
    };
    assert!(submit([2, 3], [4, 2], CellEncoding::Sextants).is_ok());
    for (density, samples, encoding) in [
        ([8, 16], [1, 1], CellEncoding::Sextants),
        ([4, 6], [1, 1], CellEncoding::Sextants),
        ([2, 3], [3, 1], CellEncoding::Sextants),
        ([1, 2], [1, 8], CellEncoding::HalfBlocks),
        ([1, 2], [0, 1], CellEncoding::HalfBlocks),
    ] {
        let error = submit(density, samples, encoding);
        assert!(matches!(error, Err(RenderError::Unsupported(_))));
    }
}

/// Meshes, quads and lights have no size in pixels: their samples are the pixels of a view as
/// many times as dense, to the bit.
#[test]
fn samples_are_the_pixels_of_a_denser_view() {
    for seed in 0..12 {
        for samples in [[1, 2], [2, 2], [4, 4]] {
            let list = |density: [u16; 2]| {
                let mut scene = scene(seed, CELLS, density);
                scene
                    .draws
                    .retain(|draw| matches!(draw, Draw::Mesh(..) | Draw::Quad(..)));
                let mut recorder = Recorder::new();
                scene.record(&mut recorder);
                recorder.finish()
            };
            let frame = |list: &Arc<SceneList>, samples| {
                let spec = RenderSpec::new().frame().samples(samples);
                CpuBackend::new().render(list, &spec).expect("drawn")
            };
            let fine = frame(&list([2 * samples[0], 3 * samples[1]]), [1, 1]);
            let sampled = frame(&list([2, 3]), samples);
            let (fine, sampled) = (
                fine.frame().expect("asked for"),
                sampled.frame().expect("asked for"),
            );
            assert_eq!(fine.pixels(), sampled.pixels());
            assert_eq!(fine.digest(), sampled.digest(), "{seed} {samples:?}");
        }
    }
}

/// More samples do not change what has a size in pixels: the sky's rows and its stars, a
/// sprite or a streak of one pixel.
#[test]
fn samples_keep_sizes_in_pixels() {
    let camera = Camera::new(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO);
    let view = View::with_density(&camera, CELLS, 2.0, [2, 4]).expect("a view");
    let lens = *view.lens();
    // The point in the middle of a pixel, ten away.
    let at = |x: f64, y: f64| {
        let right = (x + 0.5 - lens.cx) / lens.fx * 10.0;
        let up = -(y + 0.5 - lens.cy) / lens.fy * 10.0;
        Vec3::new(right, up, 0.0)
    };
    let mut recorder = Recorder::new();
    recorder.begin(&view, &Environment::DEFAULT);
    recorder.background(Background::Gradient(SkyGradient {
        horizon: Rgb::new(200, 180, 160),
        zenith: Rgb::new(20, 30, 90),
        horizon_row: 40.0,
        rise: 30.0,
        stars: Some(Stars {
            color: Rgb::WHITE,
            size: [2, 2],
            amount: 1.0,
            shift: 5,
        }),
    }));
    for (index, round) in (0_u8..).zip([false, true]) {
        let x = f64::from(10 + 6 * index);
        let sprite = Sprite::new(at(x, 20.0), 0.0, Rgb::WHITE)
            .at_least(1.0)
            .round(round)
            .tagged(7);
        recorder.draw_sprite(&sprite);
        let streak = Streak::new(at(x, 30.0), at(x, 30.0), 0.0, Rgb::WHITE).tagged(8);
        recorder.draw_streak(&streak);
    }
    let list = recorder.finish();
    let draw = |samples: [u16; 2]| {
        let options = CellOptions::new().encoding(CellEncoding::Octants);
        let spec = RenderSpec::new()
            .image(bmux_tui::image::ImagePixelFormat::Rgb8)
            .cells(options)
            .samples(samples);
        CpuBackend::new().render(&list, &spec).expect("drawn")
    };
    let one = draw([1, 1]);
    for samples in [[1, 2], [2, 2], [2, 4], [4, 4]] {
        let more = draw(samples);
        assert_eq!(more.image(), one.image(), "{samples:?}");
        assert_eq!(more.cells(), one.cells(), "{samples:?}");
    }
}

/// An image's pixels are the means of their samples.
#[test]
fn images_are_averaged() {
    use bmux_tui::image::{ImagePayload, ImagePixelFormat};

    let list = recorded(6, [3, 5]);
    let spec = RenderSpec::new()
        .frame()
        .image(ImagePixelFormat::Rgb8)
        .samples([2, 4]);
    let drawn = CpuBackend::new().render(&list, &spec).expect("drawn");
    let frame = drawn.frame().expect("asked for");
    let Some(ImagePayload::Pixels {
        bytes,
        width,
        height,
        ..
    }) = drawn.image()
    else {
        panic!("pixels");
    };
    let size = list.pixels();
    assert_eq!([*width, *height], [size.width, size.height].map(u32::from));
    let mut shown = bytes.as_chunks::<3>().0.iter();
    for y in 0..size.height {
        for x in 0..size.width {
            let mut sums = [4_u32; 3];
            for (dx, dy) in (0..4).flat_map(|dy| (0..2).map(move |dx| (dx, dy))) {
                let color = frame.pixel(x * 2 + dx, y * 4 + dy).expect("a sample");
                for (sum, value) in sums.iter_mut().zip([color.r, color.g, color.b]) {
                    *sum += u32::from(value);
                }
            }
            let mean = shown.next().expect("a pixel").map(u32::from);
            assert_eq!(mean, sums.map(|sum| sum / 8), "({x}, {y})");
        }
    }
}

/// What each encoding costs, for a frame's pixels alone and for a whole seeded scene.
#[test]
#[ignore = "a measurement; run in release with --ignored --nocapture"]
fn encoding_times() {
    use bmux_cpu_dispatch::testing::time;
    use bmux_cpu_dispatch::{Limit, with_limit};

    println!(
        "| cells | encoding | samples | kernels | encode min/median us | 1 thread frame min/median us | 8 threads frame min/median us |"
    );
    println!("| --- | --- | --- | --- | ---: | ---: | ---: |");
    let micros = |timing: bmux_cpu_dispatch::testing::Timing| {
        let us = |time: std::time::Duration| time.as_secs_f64() * 1e6;
        format!("{:.0} / {:.0}", us(timing.min), us(timing.median))
    };
    for cells in [Size::new(200, 60), Size::new(400, 120)] {
        for encoding in CellEncoding::ALL {
            for samples in [1, 2] {
                let density = encoding.density();
                let samples = [samples; 2];
                let mut recorder = Recorder::new();
                scene(5, cells, density).record(&mut recorder);
                let list = recorder.finish();
                let drawn = CpuBackend::new()
                    .render(&list, &RenderSpec::new().frame().samples(samples))
                    .expect("drawn");
                let (colors, tags) = pixels(drawn.frame().expect("asked for"));
                let options = CellOptions::new().encoding(encoding);
                for (name, limit) in [("portable", Limit::OFF), ("best", Limit::Auto)] {
                    let mut encoder = CellEncoder::new();
                    let mut out = CellFrame::default();
                    let encode = with_limit(limit, || {
                        time(|| {
                            encoder
                                .encode(
                                    &DrawnView {
                                        colors: &colors,
                                        tags: &tags,
                                        cells,
                                        samples,
                                    },
                                    &options,
                                    None,
                                    &mut out,
                                )
                                .expect("encoded");
                        })
                    });
                    let whole = |threads: usize| {
                        let threads = NonZeroUsize::new(threads).expect("some");
                        let mut backend = CpuBackend::new().threads(threads).simd(limit);
                        let spec = RenderSpec::new().cells(options).samples(samples);
                        time(|| {
                            backend.render(&list, &spec).expect("drawn");
                        })
                    };
                    println!(
                        "| {} x {} | {} | {} | {name} | {} | {} | {} |",
                        cells.width,
                        cells.height,
                        encoding.name(),
                        samples[0] * samples[1],
                        micros(encode),
                        micros(whole(1)),
                        micros(whole(8)),
                    );
                }
            }
        }
    }
}
