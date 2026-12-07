//! GIF reference outputs from gif 0.14.2 (with weezl and color_quant), and
//! head-to-head timings against `bmux_raster::gif`.
//!
//! ```sh
//! cargo run --offline --bin gif -- synth ../../packages/raster/src/gif/fixtures
//! cargo run --offline --bin gif -- freeze ../../packages/raster/src/gif/fixtures
//! cargo run --offline --release --bin gif -- bench
//! ```
//!
//! `synth` writes the hand-built streams; `make-corpus.sh` in the same directory
//! writes the encoder-made ones. `freeze` records, for every fixture and
//! `MUTATIONS` deterministic corruptions of it, what bmux's first-frame decode
//! (under two allocation budgets) and full frame iteration produce, and the
//! encoded bytes for a set of deterministic RGBA inputs.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

use codec_reference::{digest, mutate};

/// Hex digits of SHA-256 kept per decoded result.
const DIGEST: usize = 12;
/// Corruptions recorded per fixture.
const MUTATIONS: u64 = 24;
/// First-frame decode budgets: (name, max width, max height, max allocation).
const BUDGETS: [(&str, u32, u32, u64); 2] = [
    ("roomy", 65535, 65535, 1 << 26),
    ("tight", 65535, 65535, 5000),
];

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("synth") => synth(Path::new(&args[2])),
        Some("freeze") => freeze(Path::new(&args[2])),
        Some("bench") => bench(),
        _ => panic!("usage: gif synth DIR | gif freeze DIR | gif bench"),
    }
}

// ---------------------------------------------------------------- reference decode

/// bmux_raster's first-frame-on-screen decode, as written against gif 0.14.2.
fn first_frame(
    bytes: &[u8],
    max_w: u32,
    max_h: u32,
    alloc: u64,
) -> Result<(u32, u32, Vec<u8>), String> {
    let output_len = |w: u32, h: u32| -> Result<usize, String> {
        if w == 0 || h == 0 || w > max_w || h > max_h {
            return Err("image dimensions out of bounds".into());
        }
        (u64::from(w) * u64::from(h))
            .checked_mul(4)
            .filter(|&n| n <= alloc)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "image exceeds allocation limit".into())
    };
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let metadata_budget =
        std::num::NonZeroU64::new(alloc.min(50_000_000)).ok_or("image exceeds allocation limit")?;
    options.set_memory_limit(gif::MemoryLimit::Bytes(metadata_budget));
    let mut dec = options.read_info(bytes).map_err(|e| e.to_string())?;
    let (width, height) = (u32::from(dec.width()), u32::from(dec.height()));
    let len = output_len(width, height)?;
    let frame = dec
        .next_frame_info()
        .map_err(|e| e.to_string())?
        .ok_or("GIF has no frames")?;
    let (left, top, fw, fh) = (
        usize::from(frame.left),
        usize::from(frame.top),
        usize::from(frame.width),
        usize::from(frame.height),
    );
    let (w, h) = (width as usize, height as usize);
    let mut rgba = vec![0; len];
    if left == 0 && fw == w && top + fh <= h {
        dec.read_into_buffer(&mut rgba[top * w * 4..(top + fh) * w * 4])
            .map_err(|e| e.to_string())?;
    } else {
        let frame_len = fw
            .checked_mul(fh)
            .and_then(|n| n.checked_mul(4))
            .ok_or("GIF frame too large")?;
        if frame_len as u64 > alloc - len as u64 {
            return Err("GIF frame exceeds allocation limit".into());
        }
        let mut frame = vec![0; frame_len];
        dec.read_into_buffer(&mut frame)
            .map_err(|e| e.to_string())?;
        let n = fw.min(w.saturating_sub(left)) * 4;
        if n > 0 {
            for (y, row) in frame
                .chunks_exact(fw * 4)
                .take(h.saturating_sub(top))
                .enumerate()
            {
                let start = ((top + y) * w + left) * 4;
                rgba[start..start + n].copy_from_slice(&row[..n]);
            }
        }
    }
    Ok((width, height, rgba))
}

/// The same placement with `bmux_raster::gif`, as bmux_raster's decode uses it.
fn first_frame_owned(
    bytes: &[u8],
    max_w: u32,
    max_h: u32,
    alloc: u64,
) -> Result<(u32, u32, Vec<u8>), String> {
    let output_len = |w: u32, h: u32| -> Result<usize, String> {
        if w == 0 || h == 0 || w > max_w || h > max_h {
            return Err("image dimensions out of bounds".into());
        }
        (u64::from(w) * u64::from(h))
            .checked_mul(4)
            .filter(|&n| n <= alloc)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "image exceeds allocation limit".into())
    };
    if alloc == 0 {
        return Err("image exceeds allocation limit".into());
    }
    let mut dec =
        bmux_raster::gif::Decoder::new(bytes, alloc.min(50_000_000)).map_err(|e| e.to_string())?;
    let (width, height) = (u32::from(dec.width()), u32::from(dec.height()));
    let len = output_len(width, height)?;
    let frame = dec
        .next_frame_info()
        .map_err(|e| e.to_string())?
        .ok_or("GIF has no frames")?;
    let (left, top, fw, fh) = (
        usize::from(frame.left),
        usize::from(frame.top),
        usize::from(frame.width),
        usize::from(frame.height),
    );
    let (w, h) = (width as usize, height as usize);
    let mut rgba = vec![0; len];
    if left == 0 && fw == w && top + fh <= h {
        dec.read_into(&mut rgba[top * w * 4..(top + fh) * w * 4])
            .map_err(|e| e.to_string())?;
    } else {
        let frame_len = fw
            .checked_mul(fh)
            .and_then(|n| n.checked_mul(4))
            .ok_or("GIF frame too large")?;
        if frame_len as u64 > alloc - len as u64 {
            return Err("GIF frame exceeds allocation limit".into());
        }
        let mut frame = vec![0; frame_len];
        dec.read_into(&mut frame).map_err(|e| e.to_string())?;
        let n = fw.min(w.saturating_sub(left)) * 4;
        if n > 0 {
            for (y, row) in frame
                .chunks_exact(fw * 4)
                .take(h.saturating_sub(top))
                .enumerate()
            {
                let start = ((top + y) * w + left) * 4;
                rgba[start..start + n].copy_from_slice(&row[..n]);
            }
        }
    }
    Ok((width, height, rgba))
}

fn first_frame_owned_line(bytes: &[u8], budget: (u32, u32, u64)) -> String {
    match first_frame_owned(bytes, budget.0, budget.1, budget.2) {
        Ok((w, h, rgba)) => format!("ok {w} {h} {}", &digest(&rgba)[..DIGEST]),
        Err(message) => format!("err {message}"),
    }
}

fn frames_owned_line(bytes: &[u8]) -> String {
    use bmux_raster::gif::{Decoder, Disposal, DEFAULT_MEMORY_LIMIT};
    let mut summary = Vec::new();
    let mut count = 0;
    let end = match Decoder::new(bytes, DEFAULT_MEMORY_LIMIT) {
        Err(error) => format!("err {error}"),
        Ok(mut decoder) => loop {
            match decoder.next_frame() {
                Ok(Some(frame)) => {
                    count += 1;
                    let info = frame.info;
                    let dispose = match info.dispose {
                        Disposal::Any => 0,
                        Disposal::Keep => 1,
                        Disposal::Background => 2,
                        Disposal::Previous => 3,
                    };
                    for value in [info.left, info.top, info.width, info.height, info.delay] {
                        summary.extend_from_slice(&value.to_le_bytes());
                    }
                    summary.extend_from_slice(&[
                        dispose,
                        info.transparent.map_or(0, |_| 1),
                        info.transparent.unwrap_or(0),
                        u8::from(info.needs_user_input),
                    ]);
                    summary.extend_from_slice(&frame.rgba);
                    if count == 1000 {
                        break "cap".to_owned();
                    }
                }
                Ok(None) => break "end".to_owned(),
                Err(error) => break format!("err {error}"),
            }
        },
    };
    format!("{count} {} {end}", &digest(&summary)[..DIGEST])
}

fn first_frame_line(bytes: &[u8], budget: (u32, u32, u64)) -> String {
    match first_frame(bytes, budget.0, budget.1, budget.2) {
        Ok((w, h, rgba)) => format!("ok {w} {h} {}", &digest(&rgba)[..DIGEST]),
        Err(message) => format!("err {message}"),
    }
}

/// Every frame through `read_next_frame` with RGBA output and the default limit,
/// as bmux's tests iterate recordings: the frame count, a digest over each frame's
/// metadata and pixels, and how the stream ended.
fn frames_line(bytes: &[u8]) -> String {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut summary = Vec::new();
    let mut count = 0;
    let end = match options.read_info(bytes) {
        Err(error) => format!("err {error}"),
        Ok(mut decoder) => loop {
            match decoder.read_next_frame() {
                Ok(Some(frame)) => {
                    count += 1;
                    let dispose = match frame.dispose {
                        gif::DisposalMethod::Any => 0,
                        gif::DisposalMethod::Keep => 1,
                        gif::DisposalMethod::Background => 2,
                        gif::DisposalMethod::Previous => 3,
                    };
                    for value in [
                        frame.left,
                        frame.top,
                        frame.width,
                        frame.height,
                        frame.delay,
                    ] {
                        summary.extend_from_slice(&value.to_le_bytes());
                    }
                    summary.extend_from_slice(&[
                        dispose,
                        frame.transparent.map_or(0, |_| 1),
                        frame.transparent.unwrap_or(0),
                        u8::from(frame.needs_user_input),
                    ]);
                    summary.extend_from_slice(&frame.buffer);
                    if count == 1000 {
                        break "cap".to_owned();
                    }
                }
                Ok(None) => break "end".to_owned(),
                Err(error) => break format!("err {error}"),
            }
        },
    };
    format!("{count} {} {end}", &digest(&summary)[..DIGEST])
}

// ---------------------------------------------------------------- encode inputs

/// Deterministic RGBA animations for encode parity; `bmux_raster`'s tests build the
/// same ones. Each case: name, width, height, sample factor, frames (pixels, delay).
pub fn encode_cases() -> Vec<(&'static str, u16, u16, i32, Vec<(Vec<u8>, u16)>)> {
    fn image(w: u16, h: u16, f: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        (0..u32::from(h))
            .flat_map(|y| (0..u32::from(w)).map(move |x| (x, y)))
            .flat_map(|(x, y)| f(x, y))
            .collect()
    }
    let noise = |seed: u32| {
        move |x: u32, y: u32| {
            let mut v =
                (x.wrapping_mul(0x9e37_79b1) ^ y.wrapping_mul(0x85eb_ca6b)).wrapping_add(seed);
            v ^= v >> 15;
            v = v.wrapping_mul(0x2c1b_3c6d);
            v ^= v >> 12;
            v.to_le_bytes()
        }
    };
    let gradient = |x: u32, y: u32| [(x * 4) as u8, (y * 5) as u8, ((x + y) * 3) as u8, 255];
    let terminal = |frame: u32| {
        move |x: u32, y: u32| {
            let cell = (x / 8 + y / 16 * 40 + frame) % 7;
            let ink = (x % 8 + y % 16 * 3 + frame) % 5;
            match (cell, ink) {
                (0, _) => [30, 30, 30, 255],
                (_, 0) => [212, 212, 212, 255],
                (c, i) => [
                    (c * 30 + i * 10) as u8,
                    (200 - c * 20) as u8,
                    (i * 40) as u8,
                    255,
                ],
            }
        }
    };
    let alpha_noise = |x: u32, y: u32| {
        let [r, g, b, a] = noise(3)(x, y);
        [r, g, b, if a < 64 { 0 } else { a }]
    };
    vec![
        (
            "few",
            7,
            5,
            10,
            vec![
                (
                    image(7, 5, |x, y| {
                        [[0, 0, 0, 255], [255, 0, 0, 255], [0, 0, 255, 255]][((x + y) % 3) as usize]
                    }),
                    5,
                ),
                (
                    image(7, 5, |x, _| {
                        [[9, 9, 9, 255], [200, 100, 0, 255]][(x % 2) as usize]
                    }),
                    300,
                ),
            ],
        ),
        (
            "exact-256",
            16,
            16,
            10,
            vec![(
                image(16, 16, |x, y| {
                    [(x * 16) as u8, (y * 16) as u8, (x ^ y) as u8, 255]
                }),
                0,
            )],
        ),
        ("gradient", 64, 48, 10, vec![(image(64, 48, gradient), 7)]),
        (
            "gradient-best",
            64,
            48,
            1,
            vec![(image(64, 48, gradient), 7)],
        ),
        ("noise", 37, 23, 10, vec![(image(37, 23, noise(1)), 2)]),
        (
            "alpha-noise",
            41,
            29,
            10,
            vec![(image(41, 29, alpha_noise), 2)],
        ),
        (
            "transparent",
            9,
            7,
            10,
            vec![(
                image(9, 7, |x, y| {
                    if (x + y) % 4 == 0 {
                        [x as u8, y as u8, 7, 0]
                    } else {
                        [10, 20, 30, 255]
                    }
                }),
                1,
            )],
        ),
        (
            "single",
            1,
            1,
            1,
            vec![(vec![0, 0, 0, 255], 65535), (vec![255, 255, 255, 128], 1)],
        ),
        ("odd", 13, 11, 30, vec![(image(13, 11, noise(9)), 3)]),
        (
            "terminal",
            160,
            96,
            10,
            (0..4)
                .map(|f| (image(160, 96, terminal(f)), 4 + f as u16))
                .collect(),
        ),
        (
            "large",
            320,
            200,
            10,
            vec![(
                image(320, 200, |x, y| {
                    let [r, g, b, _] = noise(5)(x / 3, y / 3);
                    [r / 4 + (x / 2) as u8, g / 4 + (y / 2) as u8, b / 4, 255]
                }),
                10,
            )],
        ),
        (
            "mixed",
            30,
            20,
            10,
            vec![
                (image(30, 20, terminal(0)), 1),
                (image(30, 20, noise(2)), 65535),
                (image(30, 20, |x, _| [(x * 8) as u8, 0, 0, 255]), 2),
            ],
        ),
    ]
}

fn encode_reference(width: u16, height: u16, speed: i32, frames: &[(Vec<u8>, u16)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut bytes, width, height, &[]).unwrap();
        encoder.set_repeat(gif::Repeat::Infinite).unwrap();
        for (pixels, delay) in frames {
            let mut pixels = pixels.clone();
            let mut frame = gif::Frame::from_rgba_speed(width, height, &mut pixels, speed);
            frame.delay = *delay;
            encoder.write_frame(&frame).unwrap();
        }
    }
    bytes
}

fn encode_owned(width: u16, height: u16, speed: i32, frames: &[(Vec<u8>, u16)]) -> Vec<u8> {
    use bmux_raster::gif::{Encoder, IndexedFrame, Repeat};
    let mut encoder = Encoder::new(Vec::new(), width, height, &[]).unwrap();
    encoder.set_repeat(Repeat::Infinite).unwrap();
    for (pixels, delay) in frames {
        let mut pixels = pixels.clone();
        let mut frame = IndexedFrame::from_rgba(width, height, &mut pixels, speed).unwrap();
        frame.info.delay = *delay;
        encoder.write_frame(&frame).unwrap();
    }
    encoder.finish().unwrap()
}

// ---------------------------------------------------------------- freeze

fn fixtures(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".gif"))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let bytes = std::fs::read(dir.join(&name)).unwrap();
            (name, bytes)
        })
        .collect()
}

fn freeze(dir: &Path) {
    let mut decode = String::from(
        "# fixture\tmutation (- for none)\tfirst frame, roomy budget\tfirst frame, tight budget (= if the same)\tall frames\n\
         # from gif 0.14.2 via tools/codec-reference (`gif freeze`)\n",
    );
    let (mut lines, mut mismatches) = (0, 0);
    for (name, bytes) in fixtures(dir) {
        for mutation in std::iter::once(None).chain((0..MUTATIONS).map(Some)) {
            let input = mutation.map_or_else(|| bytes.clone(), |index| mutate(&bytes, index));
            let label = mutation.map_or_else(|| "-".to_owned(), |index| index.to_string());
            let mut results = Vec::new();
            for (budget, w, h, alloc) in BUDGETS {
                let reference = first_frame_line(&input, (w, h, alloc));
                let owned = first_frame_owned_line(&input, (w, h, alloc));
                if owned != reference {
                    mismatches += 1;
                    eprintln!(
                        "MISMATCH {name} {label} {budget}: reference {reference} owned {owned}"
                    );
                }
                results.push(reference);
            }
            let reference = frames_line(&input);
            let owned = frames_owned_line(&input);
            if owned != reference {
                mismatches += 1;
                eprintln!("MISMATCH {name} {label} frames: reference {reference} owned {owned}");
            }
            let tight = if results[1] == results[0] {
                "="
            } else {
                &results[1]
            };
            writeln!(
                decode,
                "{name}\t{label}\t{}\t{tight}\t{reference}",
                results[0]
            )
            .unwrap();
            lines += 3;
        }
    }
    std::fs::write(dir.join("decode.tsv"), decode).unwrap();
    eprintln!("decode: {lines} results, {mismatches} differ from bmux_raster::gif");

    let mut encode = String::from("# case\tSHA-256 of the GIF gif 0.14.2 writes\n");
    for (name, width, height, speed, frames) in encode_cases() {
        let bytes = encode_reference(width, height, speed, &frames);
        writeln!(encode, "{name}\t{}", digest(&bytes)).unwrap();
        let owned = encode_owned(width, height, speed, &frames);
        eprintln!(
            "{name}: {} bytes, owned {}",
            bytes.len(),
            if owned == bytes {
                "identical"
            } else {
                "DIFFERS"
            }
        );
        if owned != bytes {
            let at = owned
                .iter()
                .zip(&bytes)
                .position(|(a, b)| a != b)
                .unwrap_or(owned.len().min(bytes.len()));
            eprintln!(
                "  first difference at {at} of {} / {}: ref {:02x?} owned {:02x?}",
                bytes.len(),
                owned.len(),
                &bytes[at.saturating_sub(8)..(at + 8).min(bytes.len())],
                &owned[at.saturating_sub(8)..(at + 8).min(owned.len())]
            );
        }
    }
    std::fs::write(dir.join("encode.tsv"), encode).unwrap();
}

// ---------------------------------------------------------------- synth

/// Variable-width LZW as a GIF encoder writes it, with knobs for streams real
/// encoders rarely produce.
#[derive(Clone, Copy)]
struct Lzw {
    min_size: u8,
    /// Emit a clear code first.
    leading_clear: bool,
    /// On a full table, clear it (true) or keep coding with it (a deferred clear).
    clear_when_full: bool,
    end_code: bool,
}

impl Lzw {
    fn new(min_size: u8) -> Self {
        Self {
            min_size,
            leading_clear: true,
            clear_when_full: true,
            end_code: true,
        }
    }

    fn encode(self, indices: &[u8]) -> Vec<u8> {
        let clear = 1u32 << self.min_size;
        let mut out = Vec::new();
        let (mut buffer, mut bits) = (0u64, 0u32);
        let mut size = u32::from(self.min_size) + 1;
        let mut put = |code: u32, size: u32, out: &mut Vec<u8>| {
            buffer |= u64::from(code) << bits;
            bits += size;
            while bits >= 8 {
                out.push(buffer as u8);
                buffer >>= 8;
                bits -= 8;
            }
        };
        let mut table = std::collections::HashMap::new();
        let mut next = clear + 2;
        if self.leading_clear {
            put(clear, size, &mut out);
        }
        let mut current: Option<u32> = None;
        for &byte in indices {
            let Some(prefix) = current else {
                current = Some(u32::from(byte));
                continue;
            };
            if let Some(&code) = table.get(&(prefix, byte)) {
                current = Some(code);
                continue;
            }
            put(prefix, size, &mut out);
            if next < 4096 {
                table.insert((prefix, byte), next);
                next += 1;
                if next > (1 << size) && size < 12 {
                    size += 1;
                }
            } else if self.clear_when_full {
                put(clear, size, &mut out);
                table.clear();
                next = clear + 2;
                size = u32::from(self.min_size) + 1;
            }
            current = Some(u32::from(byte));
        }
        if let Some(code) = current {
            put(code, size, &mut out);
            if next < 4096 && next + 1 > (1 << size) && size < 12 {
                size += 1;
            }
        }
        if self.end_code {
            put(clear + 1, size, &mut out);
        }
        if bits > 0 {
            out.push(buffer as u8);
        }
        out
    }
}

/// Image data sub-blocks of at most `block` bytes, then the terminator.
fn sub_blocks(data: &[u8], block: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in data.chunks(block) {
        out.push(chunk.len() as u8);
        out.extend_from_slice(chunk);
    }
    out.push(0);
    out
}

fn screen(version: &[u8; 6], width: u16, height: u16, global: Option<&[u8]>) -> Vec<u8> {
    let mut out = version.to_vec();
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    match global {
        Some(palette) => {
            let flag = (palette.len() / 3).trailing_zeros() as u8 - 1;
            out.extend_from_slice(&[0x80 | flag, 0, 0]);
            out.extend_from_slice(palette);
        }
        None => out.extend_from_slice(&[0, 0, 0]),
    }
    out
}

struct Image<'a> {
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    interlaced: bool,
    local: Option<&'a [u8]>,
    min_size: u8,
    data: Vec<u8>,
    block: usize,
}

impl Image<'_> {
    fn write(&self, out: &mut Vec<u8>) {
        out.push(0x2c);
        for value in [self.left, self.top, self.width, self.height] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        let mut flags = if self.interlaced { 0x40 } else { 0 };
        if let Some(palette) = self.local {
            flags |= 0x80 | ((palette.len() / 3).trailing_zeros() as u8 - 1);
        }
        out.push(flags);
        if let Some(palette) = self.local {
            out.extend_from_slice(palette);
        }
        out.push(self.min_size);
        out.extend_from_slice(&sub_blocks(&self.data, self.block));
    }
}

fn control(delay: u16, dispose: u8, transparent: Option<u8>) -> Vec<u8> {
    let flags = (dispose << 2) | u8::from(transparent.is_some());
    let [lo, hi] = delay.to_le_bytes();
    vec![0x21, 0xf9, 4, flags, lo, hi, transparent.unwrap_or(0), 0]
}

fn palette(colors: usize) -> Vec<u8> {
    (0..colors)
        .flat_map(|i| {
            [
                (i * 37) as u8,
                (i * 91) as u8,
                (255usize.wrapping_sub(i * 13)) as u8,
            ]
        })
        .collect()
}

fn indices(count: usize, colors: usize, seed: usize) -> Vec<u8> {
    (0..count)
        .map(|i| ((i * i / 7 + i / 3 + seed) % colors) as u8)
        .collect()
}

fn image(width: u16, height: u16, min_size: u8, data: Vec<u8>) -> Image<'static> {
    Image {
        left: 0,
        top: 0,
        width,
        height,
        interlaced: false,
        local: None,
        min_size,
        data,
        block: 255,
    }
}

fn finish(mut out: Vec<u8>) -> Vec<u8> {
    out.push(0x3b);
    out
}

fn synth(dir: &Path) {
    let pal4 = palette(4);
    let pal256 = palette(256);
    let write = |name: &str, bytes: Vec<u8>| {
        std::fs::write(dir.join(format!("synth-{name}.gif")), bytes).unwrap()
    };
    let simple = |w: u16, h: u16, lzw: Lzw| {
        let mut out = screen(b"GIF89a", w, h, Some(&pal4));
        image(
            w,
            h,
            2,
            lzw.encode(&indices(usize::from(w) * usize::from(h), 4, 0)),
        )
        .write(&mut out);
        finish(out)
    };

    // Table fills without a clear: coding continues with 12-bit codes.
    let mut out = screen(b"GIF89a", 96, 80, Some(&pal256));
    let data = indices(96 * 80, 256, 1);
    image(
        96,
        80,
        8,
        Lzw {
            clear_when_full: false,
            ..Lzw::new(8)
        }
        .encode(&data),
    )
    .write(&mut out);
    write("deferred-clear", finish(out));

    write(
        "no-leading-clear",
        simple(
            9,
            7,
            Lzw {
                leading_clear: false,
                ..Lzw::new(2)
            },
        ),
    );
    write(
        "no-end-code",
        simple(
            9,
            7,
            Lzw {
                end_code: false,
                ..Lzw::new(2)
            },
        ),
    );
    write("gif87a", {
        let mut bytes = simple(5, 3, Lzw::new(2));
        bytes[..6].copy_from_slice(b"GIF87a");
        bytes
    });
    write("bad-magic", {
        let mut bytes = simple(5, 3, Lzw::new(2));
        bytes[..6].copy_from_slice(b"GIF90a");
        bytes
    });

    // Minimum code sizes 1 (below the spec's 2), 11 and 12 (invalid).
    for (name, min_size, colors) in [
        ("min-code-1", 1u8, 2usize),
        ("min-code-11", 11, 256),
        ("min-code-12", 12, 256),
    ] {
        let mut out = screen(b"GIF89a", 12, 10, Some(&palette(colors)));
        image(
            12,
            10,
            min_size,
            Lzw::new(min_size.min(11)).encode(&indices(120, colors, 2)),
        )
        .write(&mut out);
        write(name, finish(out));
    }

    // Extensions before and between frames: comment, plain text, XMP (with its ramp),
    // ICC, NETSCAPE loop, an unknown application, a control block split in sub-blocks.
    let mut out = screen(b"GIF89a", 6, 4, Some(&pal4));
    out.extend_from_slice(&[0x21, 0xfe, 5, b'h', b'e', b'l', b'l', b'o', 0]);
    out.extend_from_slice(&[
        0x21, 0x01, 12, 0, 0, 0, 0, 6, 0, 4, 0, 1, 1, 0, 1, 3, b'a', b'b', b'c', 0,
    ]);
    out.extend_from_slice(&[0x21, 0xff, 11]);
    out.extend_from_slice(b"XMP DataXMP");
    out.extend_from_slice(b"<x/>");
    out.extend((1..=255u8).rev());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&[0x21, 0xff, 11]);
    out.extend_from_slice(b"ICCRGBG1012");
    out.extend_from_slice(&[4, 1, 2, 3, 4, 0]);
    out.extend_from_slice(&[0x21, 0xff, 11]);
    out.extend_from_slice(b"NETSCAPE2.0");
    out.extend_from_slice(&[3, 1, 5, 0, 0]);
    out.extend_from_slice(&[0x21, 0xff, 11]);
    out.extend_from_slice(b"SOMEAPP1.00");
    out.extend_from_slice(&[2, 9, 9, 0]);
    out.extend_from_slice(&[0x21, 0xf9, 2, 1, 1, 4, 9, 30, 0, 1, 0]);
    image(6, 4, 2, Lzw::new(2).encode(&indices(24, 4, 3))).write(&mut out);
    out.extend_from_slice(&[0x21, 0xfe, 1, b'x', 0]);
    out.extend_from_slice(&control(3, 2, None));
    out.extend_from_slice(&control(9, 3, Some(1)));
    image(6, 4, 2, Lzw::new(2).encode(&indices(24, 4, 4))).write(&mut out);
    write("extensions", finish(out));

    let mut out = screen(b"GIF89a", 6, 4, Some(&pal4));
    out.extend_from_slice(&[0x21, 0x99, 1, 0, 0]);
    image(6, 4, 2, Lzw::new(2).encode(&indices(24, 4, 3))).write(&mut out);
    write("unknown-extension", finish(out));

    let mut out = screen(b"GIF89a", 6, 4, Some(&pal4));
    out.extend_from_slice(&[0x21, 0xf9, 3, 0, 1, 0, 0]);
    image(6, 4, 2, Lzw::new(2).encode(&indices(24, 4, 3))).write(&mut out);
    write("control-bad-length", finish(out));

    // Frames placed partly or wholly off the screen, wider or taller than it.
    for (name, left, top, width, height) in [
        ("offscreen-partial", 5, 4, 6, 4),
        ("offscreen-far", 100, 100, 3, 2),
        ("wider", 0, 0, 10, 3),
        ("taller", 0, 0, 8, 10),
        ("offset-full-width", 0, 2, 8, 3),
    ] {
        let mut out = screen(b"GIF89a", 8, 6, Some(&pal4));
        out.extend_from_slice(&control(5, 1, Some(2)));
        let count = usize::from(width) * usize::from(height);
        Image {
            left,
            top,
            ..image(width, height, 2, Lzw::new(2).encode(&indices(count, 4, 5)))
        }
        .write(&mut out);
        image(8, 6, 2, Lzw::new(2).encode(&indices(48, 4, 6))).write(&mut out);
        write(name, finish(out));
    }

    // Local palette only, no palette at all, indices beyond the palette.
    let mut out = screen(b"GIF89a", 7, 3, None);
    Image {
        local: Some(&pal4),
        ..image(7, 3, 2, Lzw::new(2).encode(&indices(21, 4, 7)))
    }
    .write(&mut out);
    write("local-only", finish(out));
    let mut out = screen(b"GIF89a", 7, 3, None);
    image(7, 3, 2, Lzw::new(2).encode(&indices(21, 4, 7))).write(&mut out);
    write("no-palette", finish(out));
    let mut out = screen(b"GIF89a", 7, 3, Some(&palette(2)));
    image(7, 3, 2, Lzw::new(2).encode(&indices(21, 4, 8))).write(&mut out);
    write("beyond-palette", finish(out));

    // Zero-sized frames, interlaced and not.
    for (name, width, height, interlaced) in [
        ("zero-width", 0, 4, false),
        ("zero-height-interlaced", 5, 0, true),
        ("zero-width-interlaced", 0, 3, true),
    ] {
        let mut out = screen(b"GIF89a", 5, 4, Some(&pal4));
        Image {
            interlaced,
            ..image(width, height, 2, Lzw::new(2).encode(&[]))
        }
        .write(&mut out);
        write(name, finish(out));
    }

    // Header and palette straight into the trailer, with and without a byte after it.
    let out = screen(b"GIF89a", 2, 2, Some(&pal4));
    write("trailer-only", finish(out.clone()));
    let mut padded = finish(out);
    padded.push(0);
    write("trailer-only-padded", padded);

    // Codes after the image is complete: more pixels, garbage after the end code,
    // an end code too early, a code that is not yet defined.
    let mut out = screen(b"GIF89a", 6, 4, Some(&pal4));
    image(6, 4, 2, Lzw::new(2).encode(&indices(40, 4, 9))).write(&mut out);
    write("overrun", finish(out));
    let mut out = screen(b"GIF89a", 6, 4, Some(&pal4));
    let mut data = Lzw::new(2).encode(&indices(24, 4, 9));
    data.extend_from_slice(&[0xff, 0xff, 0x13, 0x77]);
    image(6, 4, 2, data).write(&mut out);
    write("after-end", finish(out));
    let mut out = screen(b"GIF89a", 6, 4, Some(&pal4));
    image(6, 4, 2, Lzw::new(2).encode(&indices(10, 4, 9))).write(&mut out);
    write("early-end", finish(out));
    let mut out = screen(b"GIF89a", 6, 4, Some(&pal4));
    // Clear, 1, then code 7 (only 6 is defined next).
    image(6, 4, 2, vec![0x0c, 0x0e, 0x01]).write(&mut out);
    write("invalid-code", finish(out));

    // Huge logical screen or frame with tiny data: budgets decide.
    let mut out = screen(b"GIF89a", 65535, 65535, Some(&pal4));
    image(2, 2, 2, Lzw::new(2).encode(&indices(4, 4, 1))).write(&mut out);
    write("huge-screen", finish(out));
    let mut out = screen(b"GIF89a", 4, 4, Some(&pal4));
    image(65535, 65535, 2, Lzw::new(2).encode(&indices(64, 4, 1))).write(&mut out);
    write("huge-frame", finish(out));

    // One-byte sub-blocks across several 8 KiB windows, interlaced.
    let mut out = screen(b"GIF89a", 64, 64, Some(&pal256));
    Image {
        interlaced: true,
        block: 1,
        ..image(64, 64, 8, Lzw::new(8).encode(&indices(4096, 256, 11)))
    }
    .write(&mut out);
    write("byte-sub-blocks", finish(out));
}

// ---------------------------------------------------------------- bench

fn bench() {
    // A recording-like animation: 1280x720 terminal frames.
    let big: Vec<(Vec<u8>, u16)> = (0..8u32)
        .map(|f| {
            let pixels = (0..720u32)
                .flat_map(|y| (0..1280u32).map(move |x| (x, y)))
                .flat_map(|(x, y)| {
                    let cell = (x / 8 + y / 16 * 160 + f * 3) % 11;
                    let ink = (x % 8 + y % 16 * 5 + f) % 6;
                    match (cell, ink) {
                        (0..=3, _) => [30, 30, 30, 255],
                        (_, 0) => [212, 212, 212, 255],
                        (c, i) => [
                            (c * 20 + i * 10) as u8,
                            (220 - c * 15) as u8,
                            (i * 40) as u8,
                            255,
                        ],
                    }
                })
                .collect();
            (pixels, 4)
        })
        .collect();
    let photo: Vec<(Vec<u8>, u16)> = vec![(
        (0..720u32)
            .flat_map(|y| (0..1280u32).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let v = (x.wrapping_mul(0x9e37_79b1) ^ y.wrapping_mul(0x85eb_ca6b)) >> 27;
                [
                    (x / 5) as u8 ^ v as u8,
                    (y / 3) as u8,
                    ((x + y) / 8) as u8,
                    255,
                ]
            })
            .collect(),
        4,
    )];

    // Reference and owned runs alternate, so load on the machine hits both alike;
    // the minimum and the median of each are reported.
    let compare = |label: &str,
                   runs: usize,
                   mut reference: Box<dyn FnMut() -> usize + '_>,
                   mut owned: Box<dyn FnMut() -> usize + '_>| {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for _ in 0..runs {
            let started = Instant::now();
            std::hint::black_box(reference());
            a.push(started.elapsed().as_secs_f64() * 1000.0);
            let started = Instant::now();
            std::hint::black_box(owned());
            b.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        for times in [&mut a, &mut b] {
            times.sort_by(f64::total_cmp);
        }
        println!(
            "{label:<40} gif 0.14.2 min {:>8.2} ms median {:>8.2} | owned min {:>8.2} ms median {:>8.2} | median ratio {:.2}",
            a[0],
            a[runs / 2],
            b[0],
            b[runs / 2],
            b[runs / 2] / a[runs / 2]
        );
    };
    for (name, frames, runs) in [
        ("encode exact palette 1280x720 x8", &big, 11),
        ("encode NeuQuant 1280x720", &photo, 11),
    ] {
        assert_eq!(
            encode_reference(1280, 720, 10, frames),
            encode_owned(1280, 720, 10, frames)
        );
        compare(
            name,
            runs,
            Box::new(|| encode_reference(1280, 720, 10, frames).len()),
            Box::new(|| encode_owned(1280, 720, 10, frames).len()),
        );
    }
    // Stages: palettizing alone, and LZW alone on the same indices.
    for (name, frames) in [("exact", &big), ("NeuQuant", &photo)] {
        let pixels = &frames[0].0;
        compare(
            &format!("palettize {name}"),
            11,
            Box::new(|| {
                gif::Frame::from_rgba_speed(1280, 720, &mut pixels.clone(), 10)
                    .buffer
                    .len()
            }),
            Box::new(|| {
                bmux_raster::gif::IndexedFrame::from_rgba(1280, 720, &mut pixels.clone(), 10)
                    .unwrap()
                    .indices
                    .len()
            }),
        );
        let frame = gif::Frame::from_rgba_speed(1280, 720, &mut pixels.clone(), 10);
        let owned =
            bmux_raster::gif::IndexedFrame::from_rgba(1280, 720, &mut pixels.clone(), 10).unwrap();
        compare(
            &format!("lzw {name}"),
            21,
            Box::new(|| {
                let mut frame = frame.clone();
                frame.make_lzw_pre_encoded();
                frame.buffer.len()
            }),
            Box::new(|| {
                let mut encoder =
                    bmux_raster::gif::Encoder::new(Vec::new(), 1280, 720, &[]).unwrap();
                encoder.write_frame(&owned).unwrap();
                encoder.finish().unwrap().len()
            }),
        );
    }
    let animation = encode_reference(1280, 720, 10, &big);
    let photo_gif = encode_reference(1280, 720, 10, &photo);
    for (name, bytes) in [
        ("decode terminal 1280x720 x8", &animation),
        ("decode photo 1280x720", &photo_gif),
    ] {
        compare(
            name,
            21,
            Box::new(|| {
                let mut options = gif::DecodeOptions::new();
                options.set_color_output(gif::ColorOutput::RGBA);
                let mut decoder = options.read_info(bytes.as_slice()).unwrap();
                let mut total = 0;
                while let Some(frame) = decoder.read_next_frame().unwrap() {
                    total += frame.buffer.len();
                }
                total
            }),
            Box::new(|| {
                let mut decoder =
                    bmux_raster::gif::Decoder::new(bytes, bmux_raster::gif::DEFAULT_MEMORY_LIMIT)
                        .unwrap();
                let mut total = 0;
                while let Some(frame) = decoder.next_frame().unwrap() {
                    total += frame.rgba.len();
                }
                total
            }),
        );
        compare(
            &format!("{name}, first frame on screen"),
            21,
            Box::new(|| first_frame(bytes, 4096, 4096, 1 << 26).unwrap().2.len()),
            Box::new(|| {
                first_frame_owned(bytes, 4096, 4096, 1 << 26)
                    .unwrap()
                    .2
                    .len()
            }),
        );
    }
}
