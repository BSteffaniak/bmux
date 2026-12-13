//! Parity with gif 0.14.2 (with weezl and color_quant), recorded once as fixtures
//! by `tools/codec-reference` (`gif synth`, `gif freeze`), plus robustness checks.
//!
//! `fixtures/decode.tsv` holds, for every fixture and 24 deterministic corruptions
//! of it, the first frame placed on the logical screen under two allocation
//! budgets (as `bmux_raster::decode` places it) and a digest of every decoded frame
//! with its metadata, or the error text. `fixtures/encode.tsv` holds the SHA-256 of
//! the GIF written for deterministic RGBA animations.

use super::{DEFAULT_MEMORY_LIMIT, Decoder, Disposal, Encoder, IndexedFrame, Repeat};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures");
/// Hex digits of SHA-256 kept per decoded result.
const DIGEST: usize = 12;
/// First-frame budgets: max width, max height, max allocation.
const ROOMY: (u32, u32, u64) = (65535, 65535, 1 << 26);
const TIGHT: (u32, u32, u64) = (65535, 65535, 5000);

fn hex_digest(data: &[u8]) -> String {
    switchy_digest::sha256_hex(data)
}

/// The corruption `tools/codec-reference` applies for mutation `index`.
fn mutate(data: &[u8], index: u64) -> Vec<u8> {
    let mut state = index.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut out = data.to_vec();
    if out.is_empty() {
        return out;
    }
    let kind = next() % 3;
    let pos = usize::try_from(next() % out.len() as u64).unwrap();
    match kind {
        0 => out[pos] ^= 1 << (next() % 8),
        1 => out.truncate(pos),
        _ => out[pos] = next().to_le_bytes()[0],
    }
    out
}

/// The first frame placed on the logical screen, as `bmux_raster::decode` does.
fn first_frame(bytes: &[u8], (max_w, max_h, alloc): (u32, u32, u64)) -> String {
    let decode = || -> Result<(u32, u32, Vec<u8>), String> {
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
        let mut dec = Decoder::new(bytes, alloc.min(50_000_000)).map_err(|e| e.to_string())?;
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
            let frame_len = fw * fh * 4;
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
    };
    match decode() {
        Ok((w, h, rgba)) => format!("ok {w} {h} {}", &hex_digest(&rgba)[..DIGEST]),
        Err(message) => format!("err {message}"),
    }
}

/// Every frame with its metadata, digested, and how the stream ended.
fn frames(bytes: &[u8]) -> String {
    let mut summary = Vec::new();
    let mut count = 0;
    let end = match Decoder::new(bytes, DEFAULT_MEMORY_LIMIT) {
        Err(error) => format!("err {error}"),
        Ok(mut decoder) => loop {
            match decoder.next_frame() {
                Ok(Some(frame)) => {
                    count += 1;
                    let info = frame.info;
                    assert!(!info.interlaced);
                    assert_eq!(
                        frame.rgba.len(),
                        usize::from(info.width) * usize::from(info.height) * 4
                    );
                    for value in [info.left, info.top, info.width, info.height, info.delay] {
                        summary.extend_from_slice(&value.to_le_bytes());
                    }
                    summary.extend_from_slice(&[
                        info.dispose.bits(),
                        u8::from(info.transparent.is_some()),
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
    format!("{count} {} {end}", &hex_digest(&summary)[..DIGEST])
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FIXTURES}/{name}")).unwrap()
}

#[test]
fn decoding_matches_the_reference_on_the_corpus_and_its_corruptions() {
    let table = std::fs::read_to_string(format!("{FIXTURES}/decode.tsv")).unwrap();
    let mut checked = 0;
    let mut failures = Vec::new();
    for line in table.lines().filter(|line| !line.starts_with('#')) {
        let [name, mutation, roomy, tight, all] = line.split('\t').collect::<Vec<_>>()[..] else {
            panic!("malformed line {line}");
        };
        let original = fixture(name);
        let input = match mutation {
            "-" => original,
            index => mutate(&original, index.parse().unwrap()),
        };
        let tight = if tight == "=" { roomy } else { tight };
        for (what, expected, actual) in [
            ("roomy", roomy, first_frame(&input, ROOMY)),
            ("tight", tight, first_frame(&input, TIGHT)),
            ("frames", all, frames(&input)),
        ] {
            checked += 1;
            if actual != expected {
                failures.push(format!(
                    "{name} {mutation} {what}: expected {expected}, got {actual}"
                ));
            }
        }
    }
    assert!(checked > 3000, "only {checked} results checked");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Frames of RGBA pixels with their delays.
type Animation = Vec<(Vec<u8>, u16)>;

/// The RGBA animations of `tools/codec-reference`'s `encode_cases`: name, width,
/// height, sample factor, frames.
fn encode_cases() -> Vec<(&'static str, u16, u16, i32, Animation)> {
    fn image(w: u16, h: u16, f: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        (0..u32::from(h))
            .flat_map(|y| (0..u32::from(w)).map(move |x| (x, y)))
            .flat_map(|(x, y)| f(x, y))
            .collect()
    }
    fn byte(value: u32) -> u8 {
        value.to_le_bytes()[0]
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
    let gradient = |x: u32, y: u32| [byte(x * 4), byte(y * 5), byte((x + y) * 3), 255];
    let terminal = |frame: u32| {
        move |x: u32, y: u32| {
            let cell = (x / 8 + y / 16 * 40 + frame) % 7;
            let ink = (x % 8 + y % 16 * 3 + frame) % 5;
            match (cell, ink) {
                (0, _) => [30, 30, 30, 255],
                (_, 0) => [212, 212, 212, 255],
                (c, i) => [byte(c * 30 + i * 10), byte(200 - c * 20), byte(i * 40), 255],
            }
        }
    };
    let alpha_noise = |x: u32, y: u32| {
        let [r, g, b, a] = noise(3)(x, y);
        [r, g, b, if a < 64 { 0 } else { a }]
    };
    let palette3 = [[0, 0, 0, 255], [255, 0, 0, 255], [0, 0, 255, 255]];
    let palette2 = [[9, 9, 9, 255], [200, 100, 0, 255]];
    vec![
        (
            "few",
            7,
            5,
            10,
            vec![
                (image(7, 5, |x, y| palette3[((x + y) % 3) as usize]), 5),
                (image(7, 5, |x, _| palette2[(x % 2) as usize]), 300),
            ],
        ),
        (
            "exact-256",
            16,
            16,
            10,
            vec![(
                image(16, 16, |x, y| {
                    [byte(x * 16), byte(y * 16), byte(x ^ y), 255]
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
                        [byte(x), byte(y), 7, 0]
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
            (0..4_u16)
                .map(|f| (image(160, 96, terminal(u32::from(f))), 4 + f))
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
                    [r / 4 + byte(x / 2), g / 4 + byte(y / 2), b / 4, 255]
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
                (image(30, 20, |x, _| [byte(x * 8), 0, 0, 255]), 2),
            ],
        ),
    ]
}

fn encode(width: u16, height: u16, speed: i32, frames: &[(Vec<u8>, u16)]) -> Vec<u8> {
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

#[test]
fn encoding_is_byte_identical_to_the_reference() {
    let table = std::fs::read_to_string(format!("{FIXTURES}/encode.tsv")).unwrap();
    let expected: std::collections::BTreeMap<&str, &str> = table
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| line.split_once('\t').unwrap())
        .collect();
    let cases = encode_cases();
    assert_eq!(cases.len(), expected.len());
    for (name, width, height, speed, frames) in cases {
        let bytes = encode(width, height, speed, &frames);
        assert_eq!(hex_digest(&bytes), expected[name], "{name}");
        // What was written decodes back frame by frame.
        let mut decoder = Decoder::new(&bytes, DEFAULT_MEMORY_LIMIT).unwrap();
        for (pixels, delay) in &frames {
            let frame = decoder.next_frame().unwrap().unwrap();
            assert_eq!(frame.info.delay, *delay);
            assert_eq!(frame.rgba.len(), pixels.len());
        }
        assert!(decoder.next_frame().unwrap().is_none());
    }
}

#[test]
fn exact_palettes_round_trip_and_transparency_keeps_the_palette_colour() {
    let mut rgba = vec![
        10, 20, 30, 255, 1, 2, 3, 0, 40, 50, 60, 9, 4, 5, 6, 0, //
        10, 20, 30, 255, 70, 80, 90, 255, 1, 2, 3, 0, 40, 50, 60, 255,
    ];
    let frame = IndexedFrame::from_rgba(4, 2, &mut rgba, 10).unwrap();
    // Alpha is one bit; every transparent pixel took the first one's colour.
    assert_eq!(&rgba[8..16], &[40, 50, 60, 255, 1, 2, 3, 0]);
    assert_eq!(
        frame.palette.as_deref(),
        Some(&[1, 2, 3, 10, 20, 30, 40, 50, 60, 70, 80, 90][..])
    );
    assert_eq!(frame.info.transparent, Some(0));
    let mut encoder = Encoder::new(Vec::new(), 4, 2, &[]).unwrap();
    encoder.write_frame(&frame).unwrap();
    let bytes = encoder.finish().unwrap();
    let decoded = Decoder::new(&bytes, DEFAULT_MEMORY_LIMIT)
        .unwrap()
        .next_frame()
        .unwrap()
        .unwrap();
    assert_eq!(decoded.rgba, rgba);
    assert_eq!(decoded.info.dispose, Disposal::Keep);
}

#[test]
fn encoder_rejects_bad_input_without_panicking() {
    assert!(IndexedFrame::from_rgba(2, 2, &mut [0; 15], 10).is_err());
    assert!(IndexedFrame::from_rgba(1, 1, &mut [0; 4], 0).is_err());
    assert!(IndexedFrame::from_rgba(1, 1, &mut [0; 4], 31).is_err());
    assert!(Encoder::new(Vec::new(), 1, 1, &[0; 257 * 3]).is_err());
    let mut encoder = Encoder::new(Vec::new(), 2, 2, &[]).unwrap();
    let mut frame = IndexedFrame::from_rgba(2, 2, &mut [0; 16], 10).unwrap();
    frame.indices.pop();
    assert!(encoder.write_frame(&frame).is_err());
    frame.indices.push(0);
    frame.palette = None;
    assert!(encoder.write_frame(&frame).is_err());
}

/// Deterministic pseudo-random bytes.
fn noise(len: usize, mut state: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[3]
        })
        .collect()
}

#[test]
fn lzw_round_trips_through_table_resets() {
    for (min_size, len, seed) in [
        (2_u8, 0, 1_u64),
        (2, 1, 2),
        (3, 5000, 3),
        (8, 70_000, 4),
        (8, 9000, 5),
    ] {
        let mask = u8::try_from((1_u16 << min_size) - 1).unwrap_or(u8::MAX);
        // Runs make long words; noise fills the table and forces clears.
        let indices: Vec<u8> = noise(len, seed)
            .chunks(7)
            .flat_map(|chunk| {
                let run = usize::from(chunk[0] % 9) + 1;
                std::iter::repeat_n(chunk[chunk.len() - 1] & mask, run)
                    .chain(chunk.iter().map(move |b| b & mask))
            })
            .collect();
        let mut encoded = Vec::new();
        super::lzw::encode(&indices, min_size, &mut encoded);
        let mut decoder = super::lzw::Decoder::new(min_size);
        let mut out = vec![0; indices.len()];
        let mut written = 0;
        let mut input = encoded.as_slice();
        // Small output windows exercise words held across calls.
        while written < out.len() {
            let end = (written + 13).min(out.len());
            let step = decoder.decode(input, &mut out[written..end]);
            assert!(step.status.is_ok());
            input = &input[step.consumed_in..];
            written += step.consumed_out;
        }
        assert_eq!(out, indices, "min size {min_size}, {len} bytes");
        // Then only the end code (perhaps after a clear) remains.
        let mut status = Ok(super::lzw::Status::Ok);
        for _ in 0..3 {
            let step = decoder.decode(input, &mut [0; 8]);
            assert_eq!(step.consumed_out, 0);
            input = &input[step.consumed_in..];
            status = step.status;
        }
        assert_eq!(status, Ok(super::lzw::Status::Done));
    }
}

#[test]
fn arbitrary_corruption_never_panics() {
    let names: Vec<String> = std::fs::read_dir(FIXTURES)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".gif"))
        .collect();
    for name in names {
        let original = fixture(&name);
        // Every truncation of the smaller fixtures, and many layered corruptions.
        if original.len() < 2048 {
            for end in 0..original.len() {
                let _ = first_frame(&original[..end], ROOMY);
                let _ = frames(&original[..end]);
            }
        }
        let mut input = original.clone();
        for index in 0..300 {
            input = if index % 8 == 0 {
                mutate(&original, 1000 + index)
            } else {
                mutate(&input, 1000 + index)
            };
            let _ = first_frame(&input, ROOMY);
            let _ = first_frame(&input, TIGHT);
            let _ = frames(&input);
        }
    }
    // Random bytes behind a valid header.
    for seed in 1..200 {
        let mut input = b"GIF89a\x10\0\x10\0\x80\0\0\0\0\0\xff\xff\xff".to_vec();
        input.extend(noise(300, seed));
        let _ = frames(&input);
    }
}

#[test]
fn frame_and_metadata_allocation_is_bounded_by_the_memory_limit() {
    // A 65535x65535 frame with almost no data is refused before allocation.
    let huge = fixture("synth-huge-frame.gif");
    let mut decoder = Decoder::new(&huge, DEFAULT_MEMORY_LIMIT).unwrap();
    assert_eq!(decoder.next_frame().unwrap_err(), super::Error::OutOfMemory);
    // XMP and ICC metadata count against the limit.
    let extensions = fixture("synth-extensions.gif");
    assert!(Decoder::new(&extensions, DEFAULT_MEMORY_LIMIT).is_ok());
    assert_eq!(
        Decoder::new(&extensions, 100).err(),
        Some(super::Error::MemoryLimit)
    );
}

/// Screens `Compositor` shows, as `fixtures/composite.tsv` records them.
fn composited(bytes: &[u8]) -> String {
    let Ok(mut compositor) = super::Compositor::new(bytes, DEFAULT_MEMORY_LIMIT) else {
        return "err".to_owned();
    };
    let mut screens = Vec::new();
    loop {
        match compositor.next_frame() {
            Ok(Some(frame)) => {
                let screen: Vec<u8> = frame
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|p| {
                        if p[3] == 0 {
                            [0; 4]
                        } else {
                            [p[0], p[1], p[2], 255]
                        }
                    })
                    .collect();
                screens.push(format!(
                    "{}:{}",
                    &hex_digest(&screen)[..DIGEST],
                    frame.info.delay
                ));
            }
            Ok(None) if screens.is_empty() => return "none".to_owned(),
            Ok(None) => return screens.join(" "),
            Err(_) => return "err".to_owned(),
        }
    }
}

#[test]
fn compositing_matches_imagemagick_and_giflib_where_they_agree() {
    let table = std::fs::read_to_string(format!("{FIXTURES}/composite.tsv")).unwrap();
    let mut references: std::collections::BTreeMap<&str, Vec<&str>> =
        std::collections::BTreeMap::new();
    for line in table.lines().filter(|line| !line.starts_with('#')) {
        let [name, _decoder, screens] = line.split('\t').collect::<Vec<_>>()[..] else {
            panic!("malformed line {line}");
        };
        references.entry(name).or_default().push(screens);
    }
    let digests = |screens: &str| -> Vec<String> {
        screens
            .split(' ')
            .map(|screen| screen.split(':').next().unwrap_or_default().to_owned())
            .collect()
    };
    let mut agreed = 0;
    let mut failures = Vec::new();
    for (name, screens) in &references {
        // Only files both references read; the rest are in composite.tsv for
        // the record (each rejects some the other reads).
        if screens.contains(&"err") {
            continue;
        }
        let ours = composited(&fixture(name));
        // Unknown extension labels are an error here, as in gif 0.14.2, whose
        // decoding `decode.tsv` freezes; both references skip them.
        if *name == "synth-unknown-extension.gif" {
            assert_eq!(ours, "err");
            continue;
        }
        if screens.windows(2).all(|pair| pair[0] == pair[1]) {
            agreed += 1;
            if ours != screens[0] {
                failures.push(format!("{name}: expected {}, got {ours}", screens[0]));
            }
        } else if screens
            .windows(2)
            .all(|pair| digests(pair[0]) == digests(pair[1]))
        {
            // ImageMagick carries a delay over to frames without a control
            // block; giflib (and the GIF specification) does not. The screens
            // must still agree.
            agreed += 1;
            if digests(&ours) != digests(screens[0]) {
                failures.push(format!(
                    "{name}: expected screens {}, got {ours}",
                    screens[0]
                ));
            }
        }
    }
    assert!(agreed >= 10, "only {agreed} fixtures to compare");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
