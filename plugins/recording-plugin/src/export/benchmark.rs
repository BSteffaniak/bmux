//! The fb-9 export benchmark: a fixed 15 s, 24 fps terminal recording through the
//! full GIF export, reporting wall time, peak memory and output bytes.
//!
//! It is not a pass/fail test on timing. Run it in release, alone, so peak memory
//! is the export's:
//!
//! ```text
//! cargo test --release -p bmux_recording_plugin --lib export_benchmark -- --ignored --nocapture
//! ```
//!
//! `BMUX_EXPORT_BENCH_SECONDS` shortens the recording for quick runs, and
//! `BMUX_EXPORT_BENCH_OUT` keeps the file at that path; an `.mp4` or `.webm`
//! path exports a video, with the encoders `BMUX_EXPORT_BENCH_ENCODERS` names
//! (comma-separated; CPU encoders by default). `BMUX_EXPORT_BENCH_THREADS` sets the worker count.

use super::{display_track_path, export_recording, named_format};
use bmux_recording_plugin_api::{RecordingExportFormat, RecordingExportSettings};
use bmux_recording_protocol::{
    DisplayActivityKind, DisplayCursorShape, DisplayTrackEnvelope, DisplayTrackEvent,
    RECORDING_FORMAT_VERSION,
};
use std::fmt::Write as _;
use switchy_uuid::Uuid;

/// Columns and rows of the recorded terminal.
const COLS: u16 = 160;
const ROWS: u16 = 45;
/// Retina cell size in device pixels (about 8.5 x 17 logical pixels at 2x).
const CELL_W: u16 = 17;
const CELL_H: u16 = 34;
const FPS: u32 = 24;

/// A deterministic xorshift stream.
struct Rng(u64);

impl Rng {
    const fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: u64) -> usize {
        usize::try_from(self.next() % bound).unwrap_or(0)
    }
}

const WORDS: &[&str] = &[
    "cargo",
    "build",
    "--release",
    "warning:",
    "unused",
    "variable",
    "src/lib.rs",
    "Compiling",
    "bmux_raster",
    "v0.0.1",
    "Finished",
    "test",
    "result:",
    "ok.",
    "passed;",
    "failed;",
    "fn",
    "main()",
    "{",
    "}",
    "let",
    "mut",
    "écrire",
    "café",
    "naïve",
    "✓",
    "✗",
    "→",
    "λ",
    "界",
];

/// One scrolled log line: colour, bold, italic, underline and non-ASCII cells.
fn log_line(rng: &mut Rng, number: usize) -> String {
    let mut line = format!("\x1b[2m{number:>5}\x1b[0m ");
    let words = 4 + rng.below(14);
    for _ in 0..words {
        let word = WORDS[rng.below(WORDS.len() as u64)];
        let style = match rng.below(9) {
            0 => "\x1b[1;32m",
            1 => "\x1b[1;34m",
            2 => "\x1b[31m",
            3 => "\x1b[33m",
            4 => "\x1b[3;36m",
            5 => "\x1b[4;35m",
            6 => "\x1b[38;5;208m",
            7 => "\x1b[38;2;120;200;255m",
            _ => "",
        };
        line.push_str(style);
        line.push_str(word);
        line.push_str("\x1b[0m ");
    }
    line
}

/// A shell session: typed commands, scrolling coloured output, a periodic
/// full-screen status redraw, and cursor moves.
pub(super) fn benchmark_track(seconds: u64) -> Vec<DisplayTrackEnvelope> {
    let mut rng = Rng(0x00f0_0d5e_ed00_0009);
    let mut events = vec![
        DisplayTrackEnvelope {
            mono_ns: 0,
            event: DisplayTrackEvent::StreamOpened {
                client_id: Uuid::nil(),
                recording_id: Uuid::nil(),
                cell_width_px: Some(CELL_W),
                cell_height_px: Some(CELL_H),
                window_width_px: Some(COLS * CELL_W),
                window_height_px: Some(ROWS * CELL_H),
                terminal_profile: None,
            },
        },
        DisplayTrackEnvelope {
            mono_ns: 0,
            event: DisplayTrackEvent::Resize {
                cols: COLS,
                rows: ROWS,
            },
        },
    ];
    let end_ns = seconds * 1_000_000_000;
    let mut now = 0_u64;
    let mut number = 0_usize;
    let push = |events: &mut Vec<DisplayTrackEnvelope>, at: u64, data: Vec<u8>| {
        events.push(DisplayTrackEnvelope {
            mono_ns: at,
            event: DisplayTrackEvent::FrameBytes { data },
        });
    };
    while now < end_ns {
        let phase = (now / 1_000_000_000) % 5;
        if phase == 4 {
            // A one-second full-screen redraw burst, like a TUI refreshing.
            let mut screen = String::from("\x1b[H\x1b[2J");
            for row in 0..ROWS {
                let _ = write!(screen, "\x1b[{};1H", row + 1);
                let bg = 40 + (row % 8);
                let _ = write!(screen, "\x1b[{bg}m{:>3}%\x1b[0m ", rng.below(100));
                screen.push_str(&log_line(&mut rng, number));
                number += 1;
            }
            push(&mut events, now, screen.into_bytes());
            now += 125_000_000;
        } else {
            // Typing a command, then its output scrolling by.
            let command = format!(
                "\r\n\x1b[1;32muser@host\x1b[0m:\x1b[1;34m~/src\x1b[0m$ {}",
                WORDS[rng.below(WORDS.len() as u64)]
            );
            push(&mut events, now, command.into_bytes());
            events.push(DisplayTrackEnvelope {
                mono_ns: now,
                event: DisplayTrackEvent::Activity {
                    kind: DisplayActivityKind::Input,
                },
            });
            now += 30_000_000 + 10_000_000 * rng.below(5) as u64;
            for _ in 0..(3 + rng.below(12)) {
                let line = format!("\r\n{}", log_line(&mut rng, number));
                number += 1;
                push(&mut events, now, line.into_bytes());
                events.push(DisplayTrackEnvelope {
                    mono_ns: now,
                    event: DisplayTrackEvent::Activity {
                        kind: DisplayActivityKind::Output,
                    },
                });
                now += 15_000_000 + 5_000_000 * rng.below(8) as u64;
            }
        }
        events.push(DisplayTrackEnvelope {
            mono_ns: now,
            event: DisplayTrackEvent::CursorSnapshot {
                x: u16::try_from(rng.below(u64::from(COLS))).unwrap_or(0),
                y: ROWS - 1,
                visible: true,
                shape: DisplayCursorShape::Block,
                blink_enabled: false,
            },
        });
    }
    events.retain(|event| event.mono_ns < end_ns);
    events.push(DisplayTrackEnvelope {
        mono_ns: end_ns,
        event: DisplayTrackEvent::StreamClosed,
    });
    events
}

/// Write `events` as a recording directory that the export reads.
pub(super) fn write_recording(directory: &std::path::Path, events: &[DisplayTrackEnvelope]) {
    std::fs::create_dir_all(directory).unwrap();
    std::fs::write(
        directory.join("manifest.json"),
        format!(r#"{{"summary":{{"format_version":{RECORDING_FORMAT_VERSION}}}}}"#),
    )
    .unwrap();
    let mut bytes = Vec::new();
    for event in events {
        bmux_recording_protocol::write_frame(&mut bytes, event).unwrap();
    }
    std::fs::write(display_track_path(directory, Uuid::nil()), bytes).unwrap();
}

/// Peak resident set size of this process in bytes (0 where unmeasured).
#[cfg(unix)]
#[allow(clippy::cast_sign_loss)] // ru_maxrss is never negative.
fn peak_rss_bytes() -> u64 {
    // SAFETY: getrusage only writes the zeroed struct it is given.
    let usage = unsafe {
        let mut usage = core::mem::zeroed::<libc::rusage>();
        libc::getrusage(libc::RUSAGE_SELF, &raw mut usage);
        usage
    };
    let max = usage.ru_maxrss as u64;
    // macOS reports bytes, Linux kibibytes.
    if cfg!(target_os = "macos") {
        max
    } else {
        max * 1024
    }
}

/// Peak resident set size of this process in bytes (0 where unmeasured).
#[cfg(not(unix))]
const fn peak_rss_bytes() -> u64 {
    0
}

/// `BMUX_EXPORT_BENCH_SCALE` (percent of logical pixels; default 100).
fn scale_percent() -> u16 {
    std::env::var("BMUX_EXPORT_BENCH_SCALE")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(100)
}

#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn export_benchmark() {
    let seconds = std::env::var("BMUX_EXPORT_BENCH_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(15);
    let events = benchmark_track(seconds);
    let directory = std::env::temp_dir().join(format!("bmux-export-bench-{}", Uuid::new_v4()));
    write_recording(&directory, &events);
    let output = std::env::var("BMUX_EXPORT_BENCH_OUT")
        .map_or_else(|_| directory.join("out.gif"), std::path::PathBuf::from);
    let settings = RecordingExportSettings {
        threads: std::env::var("BMUX_EXPORT_BENCH_THREADS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        // Never a GPU nobody asked for.
        video_encoders: std::env::var("BMUX_EXPORT_BENCH_ENCODERS")
            .as_deref()
            .unwrap_or("software")
            .split(',')
            .map(str::to_string)
            .collect(),
        ..RecordingExportSettings::default()
    };
    let rss_before = peak_rss_bytes();
    let started = std::time::Instant::now();
    let output = export_recording(
        &directory,
        Uuid::nil(),
        output.to_str().unwrap(),
        FPS,
        scale_percent(),
        &settings,
    )
    .unwrap();
    let elapsed = started.elapsed();
    let bytes = std::fs::metadata(&output).unwrap().len();
    if named_format(output.to_str().unwrap()) != Some(RecordingExportFormat::Gif) {
        println!(
            "export_benchmark: {seconds} s at {FPS} fps to {}: {bytes} bytes, {:.3} s wall",
            output.display(),
            elapsed.as_secs_f64()
        );
        std::fs::remove_dir_all(&directory).unwrap();
        return;
    }
    let gif = std::fs::read(&output).unwrap();
    let decoder =
        bmux_raster::gif::Decoder::new(&gif, bmux_raster::gif::DEFAULT_MEMORY_LIMIT).unwrap();
    let (width, height) = (decoder.width(), decoder.height());
    let mut decoder = decoder;
    let mut frames = 0;
    while decoder.next_frame_info().unwrap().is_some() {
        frames += 1;
    }
    println!(
        "export_benchmark: {seconds} s at {FPS} fps, {COLS}x{ROWS} cells of {CELL_W}x{CELL_H} px: \
         {width}x{height} GIF, {frames} frames, {bytes} bytes, {:.3} s wall, peak RSS {} MiB \
         (before export {} MiB)",
        elapsed.as_secs_f64(),
        peak_rss_bytes() / (1024 * 1024),
        rss_before / (1024 * 1024),
    );
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Screens a GIF shows, with their durations in centiseconds.
fn playback(path: &str) -> (u16, u16, Vec<(Vec<u8>, u64)>) {
    let bytes = std::fs::read(path).unwrap();
    let mut compositor =
        bmux_raster::gif::Compositor::new(&bytes, bmux_raster::gif::DEFAULT_MEMORY_LIMIT).unwrap();
    let (width, height) = (compositor.width(), compositor.height());
    let mut screens = Vec::new();
    while let Some(frame) = compositor.next_frame().unwrap() {
        screens.push((frame.rgba.to_vec(), u64::from(frame.info.delay)));
    }
    (width, height, screens)
}

/// Compare what two exports of the same recording show, over the time both
/// last: `BMUX_EXPORT_COMPARE_A` and `_B` name the GIFs (same dimensions).
#[test]
#[ignore = "comparison: needs two exported GIFs"]
fn export_compare() {
    let (width_a, height_a, first) = playback(&std::env::var("BMUX_EXPORT_COMPARE_A").unwrap());
    let (width_b, height_b, second) = playback(&std::env::var("BMUX_EXPORT_COMPARE_B").unwrap());
    assert_eq!((width_a, height_a), (width_b, height_b));
    let total = |screens: &[(Vec<u8>, u64)]| screens.iter().map(|(_, d)| d).sum::<u64>();
    println!("durations: {} cs and {} cs", total(&first), total(&second));
    // Walk both timelines; weigh each overlap by its length.
    let (mut at_first, mut at_second) = (0, 0);
    let (mut end_first, mut end_second) = (
        first.first().map_or(0, |screen| screen.1),
        second.first().map_or(0, |screen| screen.1),
    );
    let mut now = 0;
    let (mut weighted_error, mut weighted_pixels, mut worst, mut differing) =
        (0_u128, 0_u128, 0, 0_u64);
    let mut identical_time = 0;
    while at_first < first.len() && at_second < second.len() {
        let end = end_first.min(end_second);
        let span = end - now;
        if span > 0 {
            let (screen_first, screen_second) = (&first[at_first].0, &second[at_second].0);
            let mut error = 0_u64;
            let mut pixels_differing = 0;
            for (one, other) in screen_first
                .as_chunks::<4>()
                .0
                .iter()
                .zip(screen_second.as_chunks::<4>().0)
            {
                let channels = (0..3)
                    .map(|c| u64::from(one[c].abs_diff(other[c])))
                    .sum::<u64>();
                worst = worst.max((0..3).map(|c| one[c].abs_diff(other[c])).max().unwrap_or(0));
                if channels > 0 {
                    pixels_differing += 1;
                }
                error += channels;
            }
            if pixels_differing == 0 {
                identical_time += span;
            }
            differing = differing.max(pixels_differing);
            weighted_error += u128::from(error) * u128::from(span);
            weighted_pixels += (screen_first.len() as u128 / 4) * 3 * u128::from(span);
        }
        now = end;
        if end_first == end {
            at_first += 1;
            end_first += first.get(at_first).map_or(0, |screen| screen.1);
        }
        if end_second == end {
            at_second += 1;
            end_second += second.get(at_second).map_or(0, |screen| screen.1);
        }
    }
    #[allow(clippy::cast_precision_loss)]
    let mean = weighted_error as f64 / weighted_pixels.max(1) as f64;
    println!(
        "identical for {identical_time} of {now} cs; mean channel error {mean:.4}, worst {worst}, \
         at most {differing} pixels differing in a screen"
    );
}
