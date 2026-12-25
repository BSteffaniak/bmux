//! Renderer CPU cost per frame, without a window or display: an offscreen renderer on the
//! first adapter wgpu finds (software Vulkan works: see `scripts/headless-window.sh` for
//! the lavapipe environment, or set `VK_ICD_FILENAMES` to lavapipe's ICD yourself).
//!
//! ```sh
//! nix develop --command cargo run --release -p bterm_native_renderer \
//!   --example headless_render_bench -- [--frames 120] [--warmup 10] [--json] \
//!   [--workload NAME] [--font-size 16] [--scale 1] [--decode-inline]
//! ```
//!
//! For each terminal size (80x24, 240x80, 400x120) it times these workloads:
//!
//! - `full-repaint`: every cell's text changes every frame (full damage).
//! - `scroll`: the frame moves every row up by one (`move_cells`, which the presentation
//!   reports as `moves()`) and paints only the new bottom row, as terminal output does.
//! - `glyph-churn`: full repaints cycling through 4096 distinct glyphs, more than the
//!   renderer's text raster cache holds for the smallest size, so there the working set
//!   never fits; the cache grows with the window, and holds it at the others.
//! - `idle-repeat`: the same complete frame again (no changes): the cost of a redundant
//!   present.
//! - `png-replaced`: every cell's text changes every frame, above it a 4096x4096 PNG that is
//!   another one every 30 frames, as a slide show would. Frames come at most every 16 ms. The
//!   PNGs are decoded on other threads, or within the frame with `--decode-inline`: compare
//!   the 99th percentile.
//!
//! A frame the renderer fails (the glyph atlas filling up, for one) is counted in `failed`
//! and left out of the timings; the run goes on, as the renderer recovers on the next frame.
//!
//! Per frame it reports the renderer's CPU time, `total_ns - gpu_wait_ns -
//! gpu_validation_ns` from the renderer's own telemetry (the GPU wait is excluded so a
//! slow software adapter does not count; a software adapter may still rasterize inside
//! submission, so `encode_submit` is reported apart, with `text` for text rasterization and
//! upload), the wall time of the whole `present` call, and
//! the heap allocations the render thread made during it (count and bytes, counted by
//! `bmux_bench::allocations`). `gpu_frame` and `gpu_scene` are the GPU's own times, zero where
//! the adapter reports none. Percentiles are nearest-rank over the measured frames.
//!
//! The numbers are CPU costs on this machine with this adapter; compare runs only on the
//! same machine, adapter and build profile. A software adapter's `gpu_wait` is real GPU
//! work done on the CPU (on other threads), which this benchmark leaves out on purpose.

use bmux_bench::allocations::{self, CountingAllocator};
use bmux_tui::{
    damage::Damage,
    geometry::Rect,
    image::{ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePlacement},
    paint::{LocalRect, PaintCx},
    presentation::{PreparedPresentation, PresentationState},
    style::{Color, Style},
    text::Line,
};
use bterm_native_renderer::{NativeRenderer, PhysicalSize, RendererOptions};
use std::time::{Duration, Instant};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const SIZES: [(u16, u16); 3] = [(80, 24), (240, 80), (400, 120)];
const WORKLOADS: [&str; 5] = [
    "full-repaint",
    "scroll",
    "glyph-churn",
    "idle-repeat",
    "png-replaced",
];
/// Frames between two PNGs, and how many PNGs there are: more than the renderer keeps.
const PNG_FRAMES: usize = 30;
const PNGS: u8 = 6;
/// More distinct glyphs, at their phases, than the text raster cache holds at 80x24.
const CHURN_GLYPHS: u32 = 4096;

struct Options {
    frames: usize,
    warmup: usize,
    json: bool,
    only: Option<String>,
    font_size: f32,
    scale: f32,
    decode_inline: bool,
}

fn options() -> Result<Options, String> {
    let mut options = Options {
        frames: 120,
        warmup: 10,
        json: false,
        only: None,
        font_size: RendererOptions::default().font_size,
        scale: 1.0,
        decode_inline: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--frames" => {
                options.frames = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .ok_or("--frames N")?;
            }
            "--warmup" => {
                options.warmup = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .ok_or("--warmup N")?;
            }
            "--font-size" => {
                options.font_size = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .ok_or("--font-size PIXELS")?;
            }
            "--scale" => {
                options.scale = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .ok_or("--scale FACTOR")?;
            }
            "--workload" => options.only = Some(args.next().ok_or("--workload NAME")?),
            "--decode-inline" => options.decode_inline = true,
            "--json" => options.json = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if options.frames == 0 {
        return Err("--frames must be positive".into());
    }
    Ok(options)
}

/// A glyph from a fixed pool of printable characters: ASCII, Latin-1, Greek, Cyrillic,
/// box drawing and CJK, so a large index reaches many distinct glyphs.
fn glyph(index: u32) -> char {
    const RANGES: [(u32, u32); 6] = [
        (0x21, 0x7e),
        (0xa1, 0xff),
        (0x391, 0x3c9),
        (0x410, 0x44f),
        (0x2500, 0x257f),
        (0x4e00, 0x9fff),
    ];
    let mut index = index;
    for (start, end) in RANGES {
        let span = end - start + 1;
        if index < span {
            return char::from_u32(start + index).unwrap_or('?');
        }
        index -= span;
    }
    char::from_u32(0x4e00 + index % 0x5200).unwrap_or('?')
}

fn row_text(columns: u16, frame: usize, row: u16, pool: u32) -> String {
    let frame = u32::try_from(frame).unwrap_or(u32::MAX);
    (0..columns)
        .map(|column| {
            let index = (frame * 31 + u32::from(row) * 131 + u32::from(column) * 7) % pool;
            glyph(index)
        })
        .collect()
}

/// A 4096x4096 picture that does not compress to nothing, another one for each `index`.
fn png(index: u8) -> Result<ImagePayload, String> {
    const SIDE: u32 = 4096;
    let rgba: Vec<u8> = (0..SIDE * SIDE)
        .flat_map(|at| {
            let (x, y) = (at % SIDE, at / SIDE);
            let [r, g, b, _] = (x / 16 * 0x01_00_01 + y / 16 * 0x01_00).to_le_bytes();
            let grain = ((x * 7) ^ (y * 13)).to_le_bytes()[0] & 7;
            [r ^ grain, g.wrapping_add(index * 40), b, 255]
        })
        .collect();
    Ok(ImagePayload::Png {
        bytes: bmux_raster::encode_png(SIDE, SIDE, 4, &rgba)?.into(),
        width: SIDE,
        height: SIDE,
    })
}

fn style(row: u16) -> Style {
    const COLORS: [Color; 6] = [
        Color::White,
        Color::Green,
        Color::Cyan,
        Color::Yellow,
        Color::Magenta,
        Color::Blue,
    ];
    Style::new().fg(COLORS[usize::from(row) % COLORS.len()])
}

fn paint_rows(
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
    rows: std::ops::Range<u16>,
    text: impl Fn(u16) -> String,
) {
    for row in rows {
        cx.write_line(
            LocalRect::terminal(Rect::new(0, row, area.width, 1)),
            &Line::raw(text(row)).patch_style(style(row)),
        );
    }
}

/// The frame `frame` of `workload` prepared over `state`'s committed cells.
fn prepare(
    state: &PresentationState,
    workload: &str,
    area: Rect,
    frame: usize,
    pngs: &[ImagePayload],
) -> Option<PreparedPresentation> {
    // Printable ASCII only for the ordinary workloads: a terminal's usual working set.
    let ascii = 94;
    match workload {
        "full-repaint" => state.prepare(Damage::Full, |cx| {
            paint_rows(cx, area, 0..area.height, |row| {
                row_text(area.width, frame, row, ascii)
            });
        }),
        "glyph-churn" => state.prepare(Damage::Full, |cx| {
            paint_rows(cx, area, 0..area.height, |row| {
                row_text(area.width, frame, row, CHURN_GLYPHS)
            });
        }),
        "idle-repeat" => state.prepare(Damage::Full, |cx| {
            paint_rows(cx, area, 0..area.height, |row| {
                row_text(area.width, 0, row, ascii)
            });
        }),
        "png-replaced" => state.prepare(Damage::Full, |cx| {
            paint_rows(cx, area, 0..area.height, |row| {
                row_text(area.width, frame, row, ascii)
            });
            let place = Rect::new(0, 0, area.width / 2, area.height / 2);
            cx.push_image(ImageContribution::Present(ImagePlacement {
                key: ImageKey::new("slide"),
                payload: pngs[frame / PNG_FRAMES % pngs.len()].clone(),
                destination: place,
                allocation: None,
                clip: place,
                fit: ImageFit::Stretch,
                lifecycle: ImageLifecycle::Frame,
                z: 0,
            }));
        }),
        "scroll" => state.prepare_over(|cx| {
            cx.move_cells(LocalRect::terminal(area), 1);
            let bottom = area.height - 1;
            paint_rows(cx, area, bottom..area.height, |row| {
                row_text(area.width, frame, row, ascii)
            });
        }),
        other => panic!("unknown workload {other}"),
    }
}

#[derive(Default)]
struct Samples {
    cpu_ns: Vec<u64>,
    text_ns: Vec<u64>,
    encode_submit_ns: Vec<u64>,
    failures: u64,
    last_failure: Option<String>,
    wall_ns: Vec<u64>,
    gpu_wait_ns: Vec<u64>,
    /// The GPU's own times, where it reports them.
    gpu_frame_ns: Vec<u64>,
    gpu_scene_ns: Vec<u64>,
    atlas_resets: u64,
    allocations: Vec<u64>,
    allocation_bytes: Vec<u64>,
    damage_regions: Vec<u64>,
    repaint_pixels: Vec<u64>,
    moves: Vec<u64>,
    /// Text raster cache lookups over the measured frames that hit, and that missed.
    text_hits: u64,
    text_misses: u64,
}

fn percentile(values: &[u64], percent: usize) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[(sorted.len() * percent).div_ceil(100).max(1) - 1]
}

fn run(
    workload: &str,
    columns: u16,
    rows: u16,
    options: &Options,
    pngs: &[ImagePayload],
) -> Result<Samples, Box<dyn std::error::Error>> {
    let mut renderer =
        switchy_async::owned::block_on(NativeRenderer::offscreen(RendererOptions {
            size: PhysicalSize {
                width: 64,
                height: 64,
            },
            font_size: options.font_size,
            scale_factor: options.scale,
            ..RendererOptions::default()
        }))?;
    let [cell_width, cell_height] = renderer.cell_size();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Bounded sizes.
    renderer.resize(PhysicalSize {
        width: (f32::from(columns) * cell_width).ceil() as u32,
        height: (f32::from(rows) * cell_height).ceil() as u32,
    });
    renderer.set_telemetry_enabled(true);
    if !options.decode_inline {
        // The next frame is on its way anyhow.
        renderer.decode_images_in_background(|| ());
    }
    let paced = workload == "png-replaced";
    let area = Rect::new(0, 0, columns, rows);
    let mut state = PresentationState::new(area);
    // The first frame fills the screen so the scroll workload has rows to move.
    let first = state
        .prepare(Damage::Full, |cx| {
            paint_rows(cx, area, 0..rows, |row| row_text(columns, 0, row, 94));
        })
        .ok_or("first frame not prepared")?;
    state.present_prepared(Some(first), |prepared, _| renderer.present(prepared))?;
    let mut samples = Samples::default();
    for frame in 1..=options.warmup + options.frames {
        let due = Instant::now() + Duration::from_millis(16);
        let prepared = prepare(&state, workload, area, frame, pngs).ok_or("frame not prepared")?;
        let moves = prepared.moves().len() as u64;
        let before = allocations::current();
        let started = Instant::now();
        let presented =
            state.present_prepared(Some(prepared), |prepared, _| renderer.present(prepared));
        let wall = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let allocated = allocations::current().since(before);
        if paced {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        let report = match presented {
            Ok(report) => report.ok_or("frame not presented")?,
            // A failed frame (the glyph atlas filling up, say) is a result, not the end of
            // the run: the renderer recovers on the next one. Count it and go on.
            Err(error) => {
                if frame > options.warmup {
                    samples.failures += 1;
                    samples.last_failure = Some(error.to_string());
                }
                continue;
            }
        };
        if frame <= options.warmup {
            continue;
        }
        let telemetry = report.telemetry.ok_or("renderer telemetry missing")?;
        samples.text_ns.push(telemetry.text_cpu_ns);
        samples
            .encode_submit_ns
            .push(telemetry.gpu_encode_submit_ns);
        samples.cpu_ns.push(
            telemetry
                .total_ns
                .saturating_sub(telemetry.gpu_wait_ns)
                .saturating_sub(telemetry.gpu_validation_ns),
        );
        samples.wall_ns.push(wall);
        samples.gpu_wait_ns.push(telemetry.gpu_wait_ns);
        if telemetry.gpu_timed == 1 {
            samples.gpu_frame_ns.push(telemetry.gpu_frame_ns);
            samples.gpu_scene_ns.push(telemetry.gpu_scene_ns);
        }
        samples.atlas_resets += telemetry.atlas_resets;
        samples.allocations.push(allocated.count);
        samples.allocation_bytes.push(allocated.bytes);
        samples.damage_regions.push(telemetry.damage_regions);
        samples.repaint_pixels.push(telemetry.repaint_pixels);
        samples.moves.push(moves);
        samples.text_hits += telemetry.text_cache_hits;
        samples.text_misses += telemetry.text_cache_misses;
    }
    Ok(samples)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = options()?;
    let mut results = Vec::new();
    if !options.json {
        println!(
            "workload,size,frames,failed,cpu_p50_us,cpu_p95_us,cpu_p99_us,text_p50_us,encode_submit_p50_us,wall_p50_us,wall_p99_us,gpu_wait_p50_us,allocs_p50,alloc_bytes_p50,damage_regions_p50,repaint_pixels_p50,moves_p50,text_cache_hit_percent,gpu_frame_p50_us,gpu_scene_p50_us,atlas_resets"
        );
    }
    for workload in WORKLOADS {
        if options.only.as_deref().is_some_and(|only| only != workload) {
            continue;
        }
        let pngs = if workload == "png-replaced" {
            (0..PNGS).map(png).collect::<Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        for (columns, rows) in SIZES {
            let samples = run(workload, columns, rows, &options, &pngs)?;
            let us = |values: &[u64], percent| percentile(values, percent) as f64 / 1000.0;
            let lookups = samples.text_hits + samples.text_misses;
            let hit_percent = if lookups == 0 {
                100.0
            } else {
                samples.text_hits as f64 * 100.0 / lookups as f64
            };
            let row = serde_json::json!({
                "workload": workload,
                "columns": columns,
                "rows": rows,
                "frames": samples.cpu_ns.len(),
                "failed": samples.failures,
                "last_failure": samples.last_failure,
                "text_us": {"p50": us(&samples.text_ns, 50), "p99": us(&samples.text_ns, 99)},
                "encode_submit_us": {"p50": us(&samples.encode_submit_ns, 50), "p99": us(&samples.encode_submit_ns, 99)},
                "cpu_us": {"p50": us(&samples.cpu_ns, 50), "p95": us(&samples.cpu_ns, 95), "p99": us(&samples.cpu_ns, 99)},
                "wall_us": {"p50": us(&samples.wall_ns, 50), "p95": us(&samples.wall_ns, 95), "p99": us(&samples.wall_ns, 99)},
                "gpu_wait_us": {"p50": us(&samples.gpu_wait_ns, 50), "p99": us(&samples.gpu_wait_ns, 99)},
                "gpu_frame_us": {"p50": us(&samples.gpu_frame_ns, 50), "p99": us(&samples.gpu_frame_ns, 99)},
                "gpu_scene_us": {"p50": us(&samples.gpu_scene_ns, 50), "p99": us(&samples.gpu_scene_ns, 99)},
                "atlas_resets": samples.atlas_resets,
                "allocations": {"p50": percentile(&samples.allocations, 50), "p99": percentile(&samples.allocations, 99)},
                "allocation_bytes": {"p50": percentile(&samples.allocation_bytes, 50), "p99": percentile(&samples.allocation_bytes, 99)},
                "damage_regions_p50": percentile(&samples.damage_regions, 50),
                "repaint_pixels_p50": percentile(&samples.repaint_pixels, 50),
                "moves_p50": percentile(&samples.moves, 50),
                "text_cache": {"hits": samples.text_hits, "misses": samples.text_misses, "hit_percent": hit_percent},
            });
            if options.json {
                results.push(row);
            } else {
                println!(
                    "{workload},{columns}x{rows},{},{},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{},{},{},{},{},{hit_percent:.2},{:.1},{:.1},{}",
                    samples.cpu_ns.len(),
                    samples.failures,
                    us(&samples.cpu_ns, 50),
                    us(&samples.cpu_ns, 95),
                    us(&samples.cpu_ns, 99),
                    us(&samples.text_ns, 50),
                    us(&samples.encode_submit_ns, 50),
                    us(&samples.wall_ns, 50),
                    us(&samples.wall_ns, 99),
                    us(&samples.gpu_wait_ns, 50),
                    percentile(&samples.allocations, 50),
                    percentile(&samples.allocation_bytes, 50),
                    percentile(&samples.damage_regions, 50),
                    percentile(&samples.repaint_pixels, 50),
                    percentile(&samples.moves, 50),
                    us(&samples.gpu_frame_ns, 50),
                    us(&samples.gpu_scene_ns, 50),
                    samples.atlas_resets,
                );
            }
        }
    }
    if options.json {
        println!("{}", serde_json::to_string_pretty(&results)?);
    }
    Ok(())
}
