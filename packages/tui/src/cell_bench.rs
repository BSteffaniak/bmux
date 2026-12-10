//! What the cell primitives cost at a large size: the baselines the compact-cell and picture
//! work (see `docs/development/plane-foundation-plan.md`) are measured against.
//!
//! Run with `cargo test -p bmux_tui --release cell_bench -- --ignored --nocapture`.
//! Every operation runs over a 420x90 buffer of styled, highlighted-code-like content; each
//! reports the median of several timed batches, per operation and per cell. Correctness of these
//! operations is covered by the buffer, paint and ANSI tests; this reports time only.

use std::hint::black_box;
use std::time::{Duration, Instant};

use crate::ansi::{write_ansi_frame, write_ansi_frame_diff};
use crate::buffer::Buffer;
use crate::frame::Frame;
use crate::geometry::{Point, Rect};
use crate::paint::{PaintCx, SizedCell};
use crate::style::{Color, Modifier, Style};

const WIDTH: u16 = 420;
const HEIGHT: u16 = 90;
const CELLS: u32 = WIDTH as u32 * HEIGHT as u32;
/// Timed batches per operation; the median batch is reported.
const BATCHES: usize = 9;

/// Row `y` of the content: words with a style change every few cells, like highlighted code,
/// varied by `seed` so two buffers can differ.
fn row(y: u16, seed: u64) -> Vec<(String, Style)> {
    let mut state = (u64::from(y) ^ seed).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut style = Style::new();
    (0..WIDTH)
        .map(|column| {
            if column % 6 == 0 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                style =
                    Style::new().fg(Color::Indexed(u8::try_from(state % 200).unwrap_or(0) + 16));
                if state.is_multiple_of(5) {
                    style = style.add_modifier(Modifier::BOLD);
                }
            }
            let symbol = if (state >> (column % 32)).is_multiple_of(9) {
                ' '
            } else {
                char::from(b'a' + u8::try_from((state >> (column % 40)) % 26).unwrap_or(0))
            };
            (symbol.to_string(), style)
        })
        .collect()
}

fn content(seed: u64) -> Vec<Vec<(String, Style)>> {
    (0..HEIGHT).map(|y| row(y, seed)).collect()
}

/// [`content`] with styles too rich to pack (an underline colour on every word, a hyperlink on
/// every third) and, every 16th cell, a narrow grapheme too long to store inline: the content
/// that goes through the buffer's tables (diagnostics with coloured undercurls, OSC 8 links,
/// stacked combining marks).
fn rich_content(seed: u64) -> Vec<Vec<(String, Style)>> {
    let links = [
        crate::link::LinkKey::of("https://example.com/a", None),
        crate::link::LinkKey::of("https://example.com/b", None),
    ];
    content(seed)
        .into_iter()
        .map(|cells| {
            (0_u16..)
                .zip(cells)
                .map(|(column, (symbol, style))| {
                    let word = column / 6;
                    let mut style = style
                        .add_modifier(Modifier::UNDERLINE | Modifier::UNDERLINE_CURLY)
                        .underline_color(Color::Rgb(
                            200,
                            40,
                            u8::try_from(word % 7 * 30).unwrap_or(0),
                        ));
                    if word % 3 == 0 {
                        style = style.link(links[usize::from(word % 2)]);
                    }
                    let symbol = if column % 16 == 0 {
                        format!("{symbol}\u{301}\u{302}\u{303}\u{304}")
                    } else {
                        symbol
                    };
                    (symbol, style)
                })
                .collect()
        })
        .collect()
}

fn painted(content: &[Vec<(String, Style)>]) -> Buffer {
    let mut buffer = Buffer::empty(Rect::new(0, 0, WIDTH, HEIGHT));
    for (y, cells) in (0..).zip(content) {
        for (x, (symbol, style)) in (0..).zip(cells) {
            buffer.set_cell(Point::new(x, y), symbol, *style);
        }
    }
    buffer
}

/// Time `iterations` runs of `op` per batch and report the median batch.
fn measure(name: &str, iterations: u32, cells_per_op: u32, mut op: impl FnMut()) {
    op();
    let mut batches: Vec<Duration> = (0..BATCHES)
        .map(|_| {
            let started = Instant::now();
            for _ in 0..iterations {
                op();
            }
            started.elapsed()
        })
        .collect();
    batches.sort_unstable();
    let median = batches[BATCHES / 2];
    let per_op_ns = median.as_nanos() / u128::from(iterations);
    let per_cell_ps = median.as_nanos() * 1000 / u128::from(iterations * cells_per_op.max(1));
    println!("{name}: {per_op_ns} ns/op, {per_cell_ps} ps/cell");
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn cell_bench() {
    let first = content(1);
    let second = content(2);
    let base = painted(&first);
    let mut target = Buffer::empty(Rect::new(0, 0, WIDTH, HEIGHT));
    writes("", &first, &mut target);
    copies("", &base, &second);
    diffs_and_encoding("", &first, &base, &second);
    blit("", &second, &mut target);
    pictures("", &first, &mut target);

    let first = rich_content(1);
    let second = rich_content(2);
    let base = painted(&first);
    let mut target = Buffer::empty(Rect::new(0, 0, WIDTH, HEIGHT));
    writes("rich ", &first, &mut target);
    copies("rich ", &base, &second);
    diffs_and_encoding("rich ", &first, &base, &second);
    blit("rich ", &second, &mut target);
    pictures("rich ", &first, &mut target);
}

/// Cell write: every cell through the buffer's checked write, then through a paint context.
fn writes(kind: &str, first: &[Vec<(String, Style)>], target: &mut Buffer) {
    measure(
        &format!("{kind}cell write: Buffer::set_cell, 420x90"),
        20,
        CELLS,
        || {
            for (y, cells) in (0..).zip(first) {
                for (x, (symbol, style)) in (0..).zip(cells) {
                    target.set_cell(Point::new(x, y), symbol, *style);
                }
            }
            black_box(&target);
        },
    );
    measure(
        &format!("{kind}cell write: PaintCx::replace_cells, 420x90"),
        20,
        CELLS,
        || {
            let mut frame = Frame::new(target);
            let mut cx = PaintCx::new(&mut frame);
            for (y, cells) in (0_i64..).zip(first) {
                cx.replace_cells(
                    0,
                    y,
                    cells.iter().map(|(symbol, style)| SizedCell {
                        symbol,
                        width: 1,
                        style: *style,
                    }),
                );
            }
            black_box(&frame);
        },
    );
}

/// Cell clone and copy of whole buffers and of regions.
fn copies(kind: &str, base: &Buffer, second: &[Vec<(String, Style)>]) {
    let area = base.area();
    measure(
        &format!("{kind}cell clone: Buffer::clone, 420x90"),
        50,
        CELLS,
        || {
            black_box(base.clone());
        },
    );
    let mut copy = Buffer::empty(area);
    measure(
        &format!("{kind}cell copy: Buffer::clone_from, 420x90"),
        50,
        CELLS,
        || {
            copy.clone_from(base);
            black_box(&copy);
        },
    );
    let regions = [
        Rect::new(0, 0, 140, HEIGHT),
        Rect::new(280, 0, 140, HEIGHT),
        Rect::new(140, 30, 140, 30),
    ];
    let region_cells = regions
        .iter()
        .map(|region| u32::from(region.width) * u32::from(region.height))
        .sum();
    let mut regional = painted(second);
    measure(
        &format!("{kind}cell copy: copy_regions_from, 3 regions (29400 cells)"),
        50,
        region_cells,
        || {
            regional.copy_regions_from(base, &regions);
            black_box(&regional);
        },
    );
}

/// Buffer diff (cell comparison alone, then the encoder's diff of a frame with 10% of its rows
/// changed), and the ANSI encoding of a full frame.
fn diffs_and_encoding(
    kind: &str,
    first: &[Vec<(String, Style)>],
    base: &Buffer,
    second: &[Vec<(String, Style)>],
) {
    // Painted again, so equal cells may name entries of different tables.
    let repainted = painted(first);
    measure(
        &format!("{kind}buffer diff: Buffer == Buffer (equal, repainted), 420x90"),
        200,
        CELLS,
        || {
            black_box(black_box(base) == black_box(&repainted));
        },
    );
    let equal = base.clone();
    measure(
        &format!("{kind}buffer diff: Buffer == Buffer (equal), 420x90"),
        200,
        CELLS,
        || {
            black_box(black_box(base) == black_box(&equal));
        },
    );
    let mut changed = base.clone();
    for y in (0..HEIGHT).step_by(10) {
        for (x, (symbol, style)) in (0..).zip(&second[usize::from(y)]) {
            changed.set_cell(Point::new(x, y), symbol, *style);
        }
    }
    let mut out = Vec::with_capacity(1 << 20);
    measure(
        &format!("{kind}buffer diff: write_ansi_frame_diff, 10% rows changed"),
        50,
        CELLS,
        || {
            out.clear();
            let _ = black_box(write_ansi_frame_diff(&mut out, base, &changed, None));
        },
    );
    measure(
        &format!("{kind}buffer diff: write_ansi_frame_diff, equal"),
        50,
        CELLS,
        || {
            out.clear();
            let _ = black_box(write_ansi_frame_diff(&mut out, base, &equal, None));
        },
    );

    // ANSI encode of a full frame.
    measure(
        &format!("{kind}ansi encode: write_ansi_frame, 420x90"),
        50,
        CELLS,
        || {
            out.clear();
            let _ = black_box(write_ansi_frame(&mut out, base, None));
        },
    );
    out.clear();
    let _ = write_ansi_frame(&mut out, base, None);
    println!("{kind}ansi encode: {} bytes/frame", out.len());
}

/// Region blit: one 140x90 pane's spans copied through a paint context.
fn blit(kind: &str, second: &[Vec<(String, Style)>], target: &mut Buffer) {
    let source = painted(second);
    measure(
        &format!("{kind}region blit: PaintCx::copy_cells, 140x90 (12600 cells)"),
        100,
        140 * u32::from(HEIGHT),
        || {
            let mut frame = Frame::new(target);
            let mut cx = PaintCx::new(&mut frame);
            for y in 0..HEIGHT {
                cx.copy_cells(&source, y, 140..280);
            }
            black_box(&frame);
        },
    );
}

/// Paint `content` one row at a time, each cell's whole style replaced.
fn paint_rows(cx: &mut PaintCx<'_, '_>, content: &[Vec<(String, Style)>]) {
    for (y, cells) in (0_i64..).zip(content) {
        cx.replace_cells(
            0,
            y,
            cells.iter().map(|(symbol, style)| SizedCell {
                symbol,
                width: 1,
                style: *style,
            }),
        );
    }
}

/// A small item: a filled box with a border and a title drawn over it.
fn paint_card(cx: &mut PaintCx<'_, '_>, title: &str) {
    let border = Style::new().fg(Color::Indexed(75));
    cx.fill(
        crate::paint::LocalRect::new(0, 0, 20, 6),
        " ",
        Style::new().bg(Color::Rgb(20, 24, 36)),
    );
    for x in 0..20 {
        cx.set_cell(x, 0, "─", border);
        cx.set_cell(x, 5, "─", border);
    }
    for y in 1..5 {
        cx.set_cell(0, y, "│", border);
        cx.set_cell(19, y, "│", border);
    }
    cx.write_line(
        crate::paint::LocalRect::new(2, 1, 16, 1),
        &crate::text::Line::raw(title),
    );
    cx.replace_ascii_run(2, 3, b"materialized", Style::new().fg(Color::Green));
    cx.push_hit(crate::hit::HitRegion::new(
        title.to_owned(),
        Rect::new(0, 0, 20, 6),
    ));
}

/// Pictures: recording a full frame, and replaying it (through its cells, then through its
/// operations) against painting it directly; then a plane's worth of small items.
fn pictures(kind: &str, content: &[Vec<(String, Style)>], target: &mut Buffer) {
    use crate::picture::{PictureRecording, PictureReplay};
    let area = Rect::new(0, 0, WIDTH, HEIGHT);
    measure(
        &format!("{kind}picture: direct paint (replace_cells rows into a reset frame), 420x90"),
        20,
        CELLS,
        || {
            target.reset(area);
            let mut frame = Frame::new(target);
            frame.track_writes();
            paint_rows(&mut PaintCx::new(&mut frame), content);
            black_box(&frame);
        },
    );
    measure(&format!("{kind}picture: record, 420x90"), 10, CELLS, || {
        black_box(
            PictureRecording::new(area)
                .record(|cx| paint_rows(cx, content))
                .ok(),
        );
    });
    let Ok(picture) = PictureRecording::new(area).record(|cx| paint_rows(cx, content)) else {
        return;
    };
    measure(
        &format!("{kind}picture: replay through cells into a reset frame, 420x90"),
        50,
        CELLS,
        || {
            target.reset(area);
            let mut frame = Frame::new(target);
            frame.track_writes();
            black_box(PaintCx::new(&mut frame).draw_picture(&picture, 0, 0));
        },
    );
    // A frame with tables of its own: rich cells are re-interned as they are copied.
    let mut owned = painted(content);
    measure(
        &format!("{kind}picture: replay through cells over a painted frame, 420x90"),
        50,
        CELLS,
        || {
            let mut frame = Frame::new(&mut owned);
            frame.track_writes();
            black_box(PaintCx::new(&mut frame).draw_picture(&picture, 0, 0));
        },
    );
    measure(
        &format!("{kind}picture: replay through operations into a reset frame, 420x90"),
        20,
        CELLS,
        || {
            target.reset(area);
            let mut frame = Frame::new(target);
            frame.track_writes();
            black_box(PaintCx::new(&mut frame).draw_picture_with(
                &picture,
                0,
                0,
                PictureReplay::Operations,
            ));
        },
    );
    paint_through(kind, content, target);
    if kind.is_empty() {
        picture_cards(target);
    }
    resampling(kind, content, target);
    surfaces(kind, content, target);
}

/// Recording while painting into the real frame, as the picture cache records, against a plain
/// paint and against recording into a scratch frame (cells only).
fn paint_through(kind: &str, content: &[Vec<(String, Style)>], target: &mut Buffer) {
    use crate::picture::{PictureBudget, PictureRecording};
    let area = Rect::new(0, 0, WIDTH, HEIGHT);
    let budget = PictureBudget::DEFAULT;
    measure(
        &format!("{kind}picture: record through the frame (paint + cells-only picture), 420x90"),
        20,
        CELLS,
        || {
            target.reset(area);
            let mut frame = Frame::new(target);
            frame.track_writes();
            let mut cx = PaintCx::new(&mut frame);
            black_box(
                cx.paint_through(0, 0, area, budget, |cx| paint_rows(cx, content))
                    .is_ok(),
            );
            black_box(&frame);
        },
    );
    measure(
        &format!("{kind}picture: record cells only into a scratch frame, 420x90"),
        20,
        CELLS,
        || {
            black_box(
                PictureRecording::new(area)
                    .cells_only()
                    .record(|cx| paint_rows(cx, content))
                    .ok(),
            );
        },
    );
    if !kind.is_empty() {
        return;
    }
    let titles: Vec<String> = (0..300).map(|n| format!("silver/sales/{n}")).collect();
    let mut cards = |name: &str, record: bool| {
        measure(
            &format!("picture: 300 cards 20x6, {name}"),
            20,
            300 * 120,
            || {
                target.reset(area);
                let mut frame = Frame::new(target);
                frame.track_writes();
                let mut cx = PaintCx::new(&mut frame);
                for (index, title) in (0_i32..).zip(&titles) {
                    let (x, y) = (index % 20 * 21, i64::from(index / 20) * 6);
                    let bounds = Rect::new(0, 0, 20, 6);
                    if record {
                        black_box(
                            cx.paint_through(x, y, bounds, budget, |cx| paint_card(cx, title))
                                .is_ok(),
                        );
                    } else {
                        cx.with_child(x, y, crate::paint::LocalRect::terminal(bounds), |cx| {
                            paint_card(cx, title);
                        });
                    }
                }
                black_box(&frame);
            },
        );
    };
    cards("painted again (as the recording run)", false);
    cards("each recorded through the frame", true);
}

/// A card as a component with a stable identity and a revision the scenario controls.
struct BenchCard<'a> {
    id: crate::component::LayoutId,
    title: &'a str,
    revision: u64,
}

impl crate::component::Component for BenchCard<'_> {
    fn layout(
        &self,
        constraints: crate::component::Constraints,
        _cx: &mut crate::component::LayoutCx,
    ) -> crate::component::LayoutNode {
        crate::component::LayoutNode::leaf(
            self.id.clone(),
            constraints.constrain(crate::component::LogicalSize::new(20, 6)),
        )
    }

    fn paint(&self, _layout: &crate::component::LayoutNode, cx: &mut PaintCx<'_, '_>) {
        paint_card(cx, self.title);
    }

    fn revision(&self) -> crate::component::ComponentRevision {
        crate::component::ComponentRevision::new(0, self.revision)
    }
}

/// What changes between the frames of a [`picture_cache`] scenario.
#[derive(Clone, Copy)]
enum Scenario {
    /// One card's revision changes each frame; the other 299 repeat.
    OneChanges,
    /// Every card's revision changes each frame.
    AllChange,
    /// The cards repeat, and the whole plane pans one column and row each frame (cards cut by
    /// the frame's edges included).
    Pan,
}

/// Steady frames of 300 card components painted through `paint_component`, with the picture
/// cache (as the runtime paints, verification off) and without it.
fn picture_cache(target: &mut Buffer) {
    use crate::picture::cache::{PictureCache, PictureCacheConfig};
    let area = Rect::new(0, 0, WIDTH, HEIGHT);
    let titles: Vec<String> = (0..300).map(|n| format!("silver/sales/{n}")).collect();
    let ids: Vec<crate::component::LayoutId> = (0..300)
        .map(|n| crate::component::LayoutId::new(format!("card/{n}")))
        .collect();
    for (scenario, label) in [
        (Scenario::OneChanges, "one card of 300 changes"),
        (Scenario::AllChange, "all 300 cards change"),
        (Scenario::Pan, "300 cards pan (plane-like)"),
    ] {
        for cached in [false, true] {
            let mut cache = cached.then(|| {
                Box::new(PictureCache::with_config(PictureCacheConfig {
                    verify: false,
                    ..PictureCacheConfig::DEFAULT
                }))
            });
            let mut frame_number = 0_u64;
            measure(
                &format!(
                    "picture cache: {label}, {}",
                    if cached { "cached" } else { "no cache" }
                ),
                50,
                CELLS,
                || {
                    frame_number += 1;
                    target.reset(area);
                    let mut frame = Frame::new(target);
                    frame.track_writes();
                    if let Some(lent) = cache.take() {
                        frame.lend_picture_cache(lent);
                    }
                    {
                        let mut cx = PaintCx::new(&mut frame);
                        let pan = match scenario {
                            Scenario::Pan => i32::try_from(frame_number % 40).unwrap_or(0) - 20,
                            Scenario::OneChanges | Scenario::AllChange => 0,
                        };
                        for (index, (title, id)) in (0_i32..).zip(titles.iter().zip(&ids)) {
                            let revision = match scenario {
                                Scenario::OneChanges if index == 7 => frame_number,
                                Scenario::AllChange => frame_number,
                                Scenario::OneChanges | Scenario::Pan => 0,
                            };
                            let card = BenchCard {
                                id: id.clone(),
                                title,
                                revision,
                            };
                            let x = index % 20 * 21 + pan;
                            let y = index / 20 * 6 + pan / 4;
                            let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y)) else {
                                // Cut by the left or top edge: painted at a negative offset.
                                cx.with_child(
                                    x,
                                    i64::from(y),
                                    crate::paint::LocalRect::new(0, 0, 20, 6),
                                    |cx| {
                                        crate::component::Component::paint(
                                            &card,
                                            &crate::component::LayoutNode::leaf(
                                                card.id.clone(),
                                                crate::component::LogicalSize::new(20, 6),
                                            ),
                                            cx,
                                        );
                                    },
                                );
                                continue;
                            };
                            cx.paint_component(&card, Rect::new(x, y, 20, 6));
                        }
                    }
                    cache = frame.take_picture_cache();
                    black_box(&frame);
                },
            );
            if let Some(cache) = &cache {
                println!("  {:?}", cache.stats());
            }
        }
    }
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn picture_cache_bench() {
    let mut target = Buffer::empty(Rect::new(0, 0, WIDTH, HEIGHT));
    picture_cache(&mut target);
}

/// A retained surface's viewport paint: from its cells-only picture, against painting it (a
/// surface whose limits leave no room for a picture), and a first paint, which records.
fn surfaces(kind: &str, content: &[Vec<(String, Style)>], target: &mut Buffer) {
    use crate::embedded_surface::{RetainedSurface, SurfaceIdentity, SurfaceLimits};
    let area = Rect::new(0, 0, WIDTH, HEIGHT);
    let cells = std::sync::Arc::new(painted(content));
    let images = std::sync::Arc::new(crate::image_scene::ImageScene::default());
    let surface = |max_bytes: usize| {
        RetainedSurface::new(
            SurfaceIdentity {
                owner: "bench".into(),
                generation: 1,
                revision: 1,
            },
            cells.clone(),
            images.clone(),
            SurfaceLimits {
                max_cells: CELLS as usize,
                max_bytes,
            },
        )
        .ok()
    };
    let admitted = cells.symbol_bytes();
    let (Some(painting), Some(pictured)) = (surface(admitted), surface(64 << 20)) else {
        return;
    };
    let mut paint = |name: &str, surface: &RetainedSurface, iterations: u32| {
        measure(
            &format!("{kind}surface: {name}, 420x90"),
            iterations,
            CELLS,
            || {
                target.reset(area);
                let mut frame = Frame::new(target);
                frame.track_writes();
                black_box(surface.paint_viewport(&mut PaintCx::new(&mut frame), WIDTH, HEIGHT));
            },
        );
    };
    paint(
        "viewport paint, painted (no room for a picture)",
        &painting,
        20,
    );
    paint("viewport paint from its picture", &pictured, 50);
    measure(
        &format!("{kind}surface: first viewport paint (records), 420x90"),
        10,
        CELLS,
        || {
            let Some(fresh) = surface(64 << 20) else {
                return;
            };
            target.reset(area);
            let mut frame = Frame::new(target);
            frame.track_writes();
            black_box(fresh.paint_viewport(&mut PaintCx::new(&mut frame), WIDTH, HEIGHT));
        },
    );
}

/// A plane's worth of small items drawn from their pictures, against painting each.
fn picture_cards(target: &mut Buffer) {
    let area = Rect::new(0, 0, WIDTH, HEIGHT);
    // A plane's worth of items: 20 columns x 15 rows of 20x6 cards (36,000 cells), each its own
    // picture, against painting each card.
    let titles: Vec<String> = (0..300).map(|n| format!("silver/sales/{n}")).collect();
    let cards: Vec<_> = titles
        .iter()
        .filter_map(|title| {
            crate::picture::PictureRecording::new(Rect::new(0, 0, 20, 6))
                .record(|cx| paint_card(cx, title))
                .ok()
        })
        .collect();
    measure(
        "picture: 300 cards 20x6, direct paint",
        20,
        300 * 120,
        || {
            target.reset(area);
            let mut frame = Frame::new(target);
            frame.track_writes();
            let mut cx = PaintCx::new(&mut frame);
            for (index, title) in (0_i32..).zip(&titles) {
                let (x, y) = (index % 20 * 21, i64::from(index / 20) * 6);
                cx.with_child(x, y, crate::paint::LocalRect::new(0, 0, 20, 6), |cx| {
                    paint_card(cx, title);
                });
            }
            black_box(&frame);
        },
    );
    measure("picture: 300 cards 20x6, replay", 20, 300 * 120, || {
        target.reset(area);
        let mut frame = Frame::new(target);
        frame.track_writes();
        let mut cx = PaintCx::new(&mut frame);
        for (index, card) in (0_i32..).zip(&cards) {
            black_box(cx.draw_picture(card, index % 20 * 21, i64::from(index / 20) * 6));
        }
        black_box(&frame);
    });
}

/// Pictures drawn through projections other than integer translations: a full screen minified,
/// rotated, magnified and offset by half a cell, and thumbnails of it.
fn resampling(kind: &str, content: &[Vec<(String, Style)>], target: &mut Buffer) {
    use crate::picture::PictureRecording;
    use crate::projection::Projection;
    use crate::resample::{GlyphSummary, ResampleOptions};
    let area = Rect::new(0, 0, WIDTH, HEIGHT);
    // Twice the screen each way, for a minified draw that fills it.
    let large = Rect::new(0, 0, WIDTH * 2, HEIGHT * 2);
    let Ok(large) = PictureRecording::new(large).record(|cx| {
        for (x, y) in [(0, 0), (i32::from(WIDTH), 0), (0, i64::from(HEIGHT))] {
            cx.with_child(
                x,
                y,
                crate::paint::LocalRect::new(0, 0, WIDTH, HEIGHT),
                |cx| {
                    paint_rows(cx, content);
                },
            );
        }
        cx.with_child(
            i32::from(WIDTH),
            i64::from(HEIGHT),
            crate::paint::LocalRect::new(0, 0, WIDTH, HEIGHT),
            |cx| paint_rows(cx, content),
        );
    }) else {
        return;
    };
    let Ok(screen) = PictureRecording::new(area).record(|cx| paint_rows(cx, content)) else {
        return;
    };
    let centre = [f64::from(WIDTH) / 2.0, f64::from(HEIGHT) / 2.0];
    let rotation = Projection::translate(-centre[0], -centre[1])
        .and_then(|p| p.then(&Projection::rotate(0.2)?))
        .and_then(|p| p.then(&Projection::translate(centre[0], centre[1])?));
    let cases = [
        (
            "downscale 0.5 (Braille)",
            &large,
            Projection::scale(0.5),
            ResampleOptions::DEFAULT,
        ),
        (
            "downscale 0.5 (representative)",
            &large,
            Projection::scale(0.5),
            ResampleOptions::new().glyphs(GlyphSummary::Representative),
        ),
        (
            "rotate 0.2 rad at scale 1",
            &screen,
            rotation,
            ResampleOptions::DEFAULT,
        ),
        (
            "upscale 2x",
            &screen,
            Projection::scale(2.0),
            ResampleOptions::DEFAULT,
        ),
        (
            "half-cell offset at scale 1",
            &screen,
            Projection::translate(0.5, 0.5),
            ResampleOptions::DEFAULT,
        ),
    ];
    for (name, picture, projection, options) in cases {
        let Ok(projection) = projection else {
            continue;
        };
        measure(
            &format!("{kind}resample: {name}, 420x90 frame"),
            10,
            CELLS,
            || {
                target.reset(area);
                let mut frame = Frame::new(target);
                frame.track_writes();
                black_box(
                    PaintCx::new(&mut frame)
                        .draw_picture_resampled(picture, &projection, options)
                        .ok(),
                );
            },
        );
    }
    measure(
        &format!("{kind}resample: thumbnail 840x180 to 84x18"),
        10,
        84 * 18,
        || {
            black_box(
                large
                    .thumbnail(crate::geometry::Size::new(84, 18), ResampleOptions::DEFAULT)
                    .ok(),
            );
        },
    );
}
