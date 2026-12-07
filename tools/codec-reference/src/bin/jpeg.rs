//! JPEG reference outputs from zune-jpeg 0.5.15, and head-to-head timings
//! against `bmux_raster::jpeg`.
//!
//! ```sh
//! cargo run --offline --release --bin jpeg -- freeze ../../packages/raster/src/jpeg/fixtures
//! cargo run --offline --release --bin jpeg -- compare ../../packages/raster/src/jpeg/fixtures [MUTATIONS]
//! cargo run --offline --release --bin jpeg -- bench FILE...
//! ```
//!
//! Run in release: that is the profile BMUX ships, and the reference's integer
//! arithmetic wraps there (debug builds trap on some damaged files instead).
//!
//! `freeze` records, for every fixture and `MUTATIONS` deterministic corruptions
//! of it, what bmux's JPEG decode (as `bmux_raster` wrote it against zune-jpeg:
//! non-strict, caller dimension limits, grayscale kept as one channel and every
//! other color space converted to RGB) produces: dimensions, channels and a
//! digest of the samples, or the stage that failed.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

use codec_reference::{digest, mutate};
use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};

/// Corruptions recorded per fixture.
const MUTATIONS: u64 = 40;
/// Frames larger than this many output bytes are not decoded (as bmux's
/// allocation budget would refuse them).
const MAX_OUTPUT: usize = 64 << 20;
const MAX_EDGE: u32 = 65535;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("freeze") => freeze(Path::new(&args[2])),
        Some("compare") => compare(
            Path::new(&args[2]),
            args.get(3).map_or(MUTATIONS, |n| n.parse().unwrap()),
        ),
        Some("bench") => bench(&args[2..]),
        Some(mode @ ("profile" | "profile-reference")) => {
            let bytes = std::fs::read(&args[2]).unwrap();
            for _ in 0..args[3].parse::<usize>().unwrap() {
                std::hint::black_box(if mode == "profile" {
                    owned(&bytes)
                } else {
                    reference(&bytes)
                });
            }
        }
        _ => panic!("usage: jpeg freeze DIR | jpeg compare DIR | jpeg bench FILE..."),
    }
}

/// What a decode produced.
#[derive(PartialEq, Eq)]
enum Outcome {
    Pixels {
        width: u32,
        height: u32,
        channels: u8,
        samples: Vec<u8>,
    },
    /// Headers were rejected.
    Header,
    /// Too large for the output budget.
    Limit,
    /// Decoding the image data failed.
    Decode,
    /// The decoder panicked.
    Panic,
}

impl Outcome {
    fn record(&self) -> String {
        match self {
            Self::Pixels {
                width,
                height,
                channels,
                samples,
            } => {
                format!("{width}\t{height}\t{channels}\t{}", &digest(samples)[..16])
            }
            Self::Header => "header".into(),
            Self::Limit => "limit".into(),
            Self::Decode => "decode".into(),
            Self::Panic => "panic".into(),
        }
    }
}

/// bmux_raster's JPEG decode as written against zune-jpeg 0.5.15.
fn reference(bytes: &[u8]) -> Outcome {
    std::panic::catch_unwind(|| {
        let options = DecoderOptions::default()
            .set_strict_mode(false)
            .set_max_width(MAX_EDGE as usize)
            .set_max_height(MAX_EDGE as usize);
        let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), options);
        if decoder.decode_headers().is_err() {
            return Outcome::Header;
        }
        let Some((w, h)) = decoder.dimensions() else {
            return Outcome::Header;
        };
        let color = match decoder.input_colorspace() {
            Some(c @ (ColorSpace::Luma | ColorSpace::LumaA | ColorSpace::RGBA)) => c,
            _ => ColorSpace::RGB,
        };
        decoder.set_options(decoder.options().jpeg_set_out_colorspace(color));
        let channels = color.num_components();
        let len = w * h * channels;
        if len > MAX_OUTPUT {
            return Outcome::Limit;
        }
        let mut samples = vec![0; len];
        if decoder.decode_into(&mut samples).is_err() {
            return Outcome::Decode;
        }
        Outcome::Pixels {
            width: w as u32,
            height: h as u32,
            channels: channels as u8,
            samples,
        }
    })
    .unwrap_or(Outcome::Panic)
}

fn owned(bytes: &[u8]) -> Outcome {
    let Ok(decoder) = bmux_raster::jpeg::Decoder::new(bytes, MAX_EDGE, MAX_EDGE) else {
        return Outcome::Header;
    };
    let (width, height, channels) = (decoder.width(), decoder.height(), decoder.channels());
    let len = decoder.output_len();
    if len > MAX_OUTPUT {
        return Outcome::Limit;
    }
    let mut samples = vec![0; len];
    match decoder.decode_into(&mut samples) {
        Ok(()) => Outcome::Pixels {
            width,
            height,
            channels,
            samples,
        },
        Err(_) => Outcome::Decode,
    }
}

fn fixtures(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "jpg"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(p).unwrap(),
            )
        })
        .collect()
}

/// Every case: each fixture (mutation "-") and its first `mutations` corruptions.
/// Past the recorded ones, corruptions compound (each applies to the previous), and
/// every prefix of the fixture is added.
fn cases(dir: &Path, mutations: u64) -> Vec<(String, String, Vec<u8>)> {
    let mut out = Vec::new();
    for (name, bytes) in fixtures(dir) {
        out.push((name.clone(), "-".to_owned(), bytes.clone()));
        if mutations > MUTATIONS {
            for end in 0..bytes.len() {
                out.push((name.clone(), format!("prefix {end}"), bytes[..end].to_vec()));
            }
        }
        let mut compound = bytes.clone();
        for index in 0..mutations {
            let mutated = if index < MUTATIONS {
                mutate(&bytes, index)
            } else {
                compound = mutate(&compound, index);
                if compound.len() < bytes.len() / 2 {
                    compound = bytes.clone();
                }
                compound.clone()
            };
            out.push((name.clone(), index.to_string(), mutated));
        }
    }
    out
}

fn freeze(dir: &Path) {
    let mut text =
        String::from("# fixture\tmutation\twidth\theight\tchannels\tsha256[..16] | failure\n");
    for (name, mutation, bytes) in cases(dir, MUTATIONS) {
        writeln!(text, "{name}\t{mutation}\t{}", reference(&bytes).record()).unwrap();
    }
    std::fs::write(dir.join("expected.tsv"), text).unwrap();
}

/// Differences between the reference and the owned decoder, with sample
/// error statistics where both produced pixels.
fn compare(dir: &Path, mutations: u64) {
    let (mut same, mut different) = (0, 0);
    for (name, mutation, bytes) in cases(dir, mutations) {
        let (r, o) = (reference(&bytes), owned(&bytes));
        if r == o {
            same += 1;
            continue;
        }
        different += 1;
        let detail = match (&r, &o) {
            (
                Outcome::Pixels {
                    samples: a,
                    width,
                    height,
                    channels,
                },
                Outcome::Pixels { samples: b, .. },
            ) if a.len() == b.len() => {
                let diffs: Vec<u32> = a
                    .iter()
                    .zip(b)
                    .map(|(&x, &y)| u32::from(x.abs_diff(y)))
                    .collect();
                let max = diffs.iter().max().unwrap();
                let count = diffs.iter().filter(|&&d| d != 0).count();
                let first = diffs.iter().position(|&d| d != 0).unwrap();
                let pixel = first / usize::from(*channels);
                format!(
                    "{width}x{height}x{channels}: {count} samples differ, max {max}, mean {:.4}, first at x={} y={}",
                    f64::from(diffs.iter().sum::<u32>()) / diffs.len() as f64,
                    pixel % *width as usize,
                    pixel / *width as usize
                )
            }
            _ => format!("reference {} owned {}", r.record(), o.record()),
        };
        println!("{name}\t{mutation}\t{detail}");
    }
    println!("{same} identical, {different} different");
}

/// Fastest decode time of each file under both decoders, alternating between
/// them so background load affects both alike.
fn bench(files: &[String]) {
    for file in files {
        let bytes = std::fs::read(file).unwrap();
        let runs = if bytes.len() > 1 << 20 { 15 } else { 201 };
        let time = |f: &dyn Fn() -> Outcome| {
            let start = Instant::now();
            std::hint::black_box(f());
            start.elapsed().as_secs_f64() * 1e3
        };
        let (mut zune, mut owned_ms) = (f64::MAX, f64::MAX);
        for _ in 0..runs {
            zune = zune.min(time(&|| reference(&bytes)));
            owned_ms = owned_ms.min(time(&|| owned(&bytes)));
        }
        let exact = reference(&bytes) == owned(&bytes);
        println!(
            "{file}\tzune {zune:.3} ms\towned {owned_ms:.3} ms\tratio {:.2}\texact {exact}",
            owned_ms / zune
        );
    }
}
