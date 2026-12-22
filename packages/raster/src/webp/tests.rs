use super::{Body, Chunk, decode, decode_image};
use bmux_cpu_dispatch::testing::for_each_tier;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const MAX_EDGE: u32 = 16383;
const MAX_ALLOC: u64 = 1 << 30;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/webp/fixtures")
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(fixtures().join(format!("{name}.webp"))).unwrap()
}

fn digest(bytes: &[u8]) -> String {
    let mut out = String::new();
    for byte in &switchy_digest::sha256(bytes)[..8] {
        write!(out, "{byte:02x}").unwrap();
    }
    out
}

/// `(name, width, height, digest)` rows of `expected.tsv`.
fn expected() -> Vec<(String, u32, u32, String)> {
    std::fs::read_to_string(fixtures().join("expected.tsv"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            (
                f[0].to_owned(),
                f[1].parse().unwrap(),
                f[2].parse().unwrap(),
                f[3].to_owned(),
            )
        })
        .collect()
}

/// Every vendored still image decodes to exactly the RGBA that libwebp's
/// `dwebp -pam` produced (lossy, lossless, alpha and `VP8X` files alike).
#[test]
fn matches_dwebp_exactly() {
    let rows = expected();
    assert!(rows.len() >= 70);
    for (name, w, h, want) in rows {
        for_each_tier(|tier| {
            let raster = decode(&fixture(&name), MAX_EDGE, MAX_EDGE, MAX_ALLOC)
                .unwrap_or_else(|e| panic!("{name}, {tier}: {e}"));
            assert_eq!((raster.width, raster.height), (w, h), "{name}, {tier}");
            assert_eq!(digest(&raster.rgba), want, "{name}, {tier}");
        });
    }
}

/// The first frame (lossy with `ALPH`, 40x30 at (10, 6)) lands on a
/// transparent 64x48 canvas; the `ANIM` background color is ignored.
#[test]
fn first_animation_frame_on_transparent_canvas() {
    let decoded = decode_image(&fixture("anim_offset"), MAX_EDGE, MAX_EDGE, MAX_ALLOC).unwrap();
    assert!(decoded.has_alpha);
    let r = decoded.raster;
    assert_eq!((r.width, r.height), (64, 48));
    let mut frame = Vec::new();
    for (y, row) in r.rgba.as_chunks::<{ 64 * 4 }>().0.iter().enumerate() {
        for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
            if (10..50).contains(&x) && (6..36).contains(&y) {
                frame.extend_from_slice(px);
            } else {
                assert_eq!(*px, [0; 4], "({x}, {y})");
            }
        }
    }
    // `webpmux -get frame 1` then `dwebp -pam`.
    assert_eq!(digest(&frame), "ea6d3b58ca2dabbe");
}

#[test]
fn limits_are_checked_before_decoding() {
    let bytes = fixture("test");
    let exact = 128 * 128 * 4;
    assert!(decode(&bytes, 128, 128, exact).is_ok());
    assert!(decode(&bytes, 127, 128, exact).is_err());
    assert!(decode(&bytes, 128, 127, exact).is_err());
    assert!(decode(&bytes, 128, 128, exact - 1).is_err());
    let lossless = fixture("lossless_vec_2_0");
    assert!(decode(&lossless, 128, 128, exact).is_ok());
    assert!(decode(&lossless, 128, 128, exact - 1).is_err());
}

fn riff(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut body = b"WEBP".to_vec();
    for (tag, payload) in chunks {
        body.extend_from_slice(*tag);
        body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        body.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut file = b"RIFF".to_vec();
    file.extend_from_slice(&(body.len() as u32).to_le_bytes());
    file.extend_from_slice(&body);
    file
}

#[test]
fn huge_declared_sizes_are_rejected_by_limits() {
    // A VP8L header declaring 16384x16384, with almost no data.
    let mut vp8l = vec![0x2f];
    vp8l.extend_from_slice(&(0x3fff_u32 | 0x3fff << 14 | 1 << 28).to_le_bytes());
    vp8l.extend_from_slice(&[0; 8]);
    let file = riff(&[(b"VP8L", &vp8l)]);
    assert!(decode(&file, MAX_EDGE, MAX_EDGE, MAX_ALLOC).is_err());
    assert!(decode(&file, 16384, 16384, 1 << 20).is_err());
    // A VP8X canvas of 2^24 x 2^24 is rejected before its chunks are read.
    let vp8x = [0x10, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
    let file = riff(&[(b"VP8X", &vp8x)]);
    assert!(decode(&file, u32::MAX, u32::MAX, u64::MAX).is_err());
    // A VP8 keyframe of 16383x16383 with truncated partitions.
    let mut vp8 = vec![0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a, 0xff, 0x3f, 0xff, 0x3f];
    vp8.extend_from_slice(&[0; 20]);
    let file = riff(&[(b"VP8 ", &vp8)]);
    assert!(decode(&file, MAX_EDGE, MAX_EDGE, 1 << 20).is_err());
}

#[test]
fn malformed_containers_are_rejected() {
    let good = fixture("small_13x1");
    assert!(decode(&good, MAX_EDGE, MAX_EDGE, MAX_ALLOC).is_ok());
    // RIFF size beyond the data.
    let mut bad = good.clone();
    bad[4] = bad[4].wrapping_add(2);
    assert!(decode(&bad, MAX_EDGE, MAX_EDGE, MAX_ALLOC).is_err());
    // Not WebP.
    assert!(decode(b"RIFF\x04\0\0\0WAVE", MAX_EDGE, MAX_EDGE, MAX_ALLOC).is_err());
    // A VP8X file without image data, and one with a wrong VP8X size.
    let vp8x = [0, 0, 0, 0, 13, 0, 0, 0, 0, 0];
    assert!(decode(&riff(&[(b"VP8X", &vp8x)]), MAX_EDGE, MAX_EDGE, MAX_ALLOC).is_err());
    assert!(
        decode(
            &riff(&[(b"VP8X", &vp8x[..9])]),
            MAX_EDGE,
            MAX_EDGE,
            MAX_ALLOC
        )
        .is_err()
    );
    // A 14x1 VP8X canvas does not match its 13x1 bitstream.
    let chunks = chunks(&good);
    let mismatched = riff(&[(b"VP8X", &vp8x), (&chunks[0].0, &chunks[0].1)]);
    assert!(decode(&mismatched, MAX_EDGE, MAX_EDGE, MAX_ALLOC).is_err());
    let canvas = [0, 0, 0, 0, 12, 0, 0, 0, 0, 0];
    let matched = riff(&[(b"VP8X", &canvas), (&chunks[0].0, &chunks[0].1)]);
    assert_eq!(
        decode(&matched, MAX_EDGE, MAX_EDGE, MAX_ALLOC),
        decode(&good, MAX_EDGE, MAX_EDGE, MAX_ALLOC)
    );
}

/// The chunks of a file, in order.
fn chunks(file: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
    let body = Body {
        riff: &file[12..],
        all: &file[12..],
    };
    let mut out = Vec::new();
    let mut offset = 0;
    while let Some(chunk) = Chunk::parse(body, offset).unwrap() {
        out.push((chunk.tag, chunk.payload.to_vec()));
        offset = chunk.next;
    }
    out
}

/// Truncating any chunk's payload at any length, in an otherwise valid
/// container, never panics and is rejected wherever the decoder needs the
/// missing data.
#[test]
fn truncated_chunks_never_panic() {
    for name in [
        "small_13x1",
        "vp80-00-comprehensive-007",
        "very_short",
        "lossless_vec_1_3",
        "lossless_vec_1_15",
        "dual_transform",
        "one_color_no_palette",
        "alpha_filter_3",
        "alpha_no_compression",
        "alpha_ll_crop",
        "bryce_crop_17",
        "anim_offset",
    ] {
        let original = chunks(&fixture(name));
        for k in 0..original.len() {
            for n in 0..original[k].1.len() {
                let mut parts = original.clone();
                parts[k].1.truncate(n);
                let refs: Vec<(&[u8; 4], &[u8])> =
                    parts.iter().map(|(t, p)| (t, p.as_slice())).collect();
                let _ = decode(&riff(&refs), 1024, 1024, 1 << 22);
            }
        }
        // Truncating the file itself is always an error.
        let bytes = fixture(name);
        for n in 0..bytes.len() {
            assert!(
                decode(&bytes[..n], 1024, 1024, 1 << 22).is_err(),
                "{name} at {n}"
            );
        }
    }
}

/// One deterministic corruption per index, after the JPEG tests' `mutate`.
fn mutate(data: &[u8], index: u64) -> Vec<u8> {
    let mut state = index.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut out = data.to_vec();
    let pos = (next() % out.len() as u64) as usize;
    match next() % 3 {
        0 => out[pos] ^= 1 << (next() % 8),
        1 => out[pos] = next() as u8,
        _ => {
            let pos2 = (next() % out.len() as u64) as usize;
            out[pos2] ^= 0xff;
            out[pos] = 0;
        }
    }
    out
}

#[test]
fn corrupted_fixtures_never_panic() {
    let mut names: Vec<String> = expected().into_iter().map(|(name, ..)| name).collect();
    names.push("anim_offset".into());
    for name in names {
        let bytes = fixture(&name);
        // Keep the RIFF size intact so the bitstreams themselves are corrupted.
        let count = std::env::var("WEBP_MUTATIONS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(24);
        for index in 0..count {
            let mut corrupt = mutate(&bytes[12..], index);
            corrupt.splice(0..0, bytes[..12].iter().copied());
            let _ = decode(&corrupt, 4096, 4096, 1 << 26);
        }
    }
}

#[cfg(feature = "formats")]
#[test]
fn generic_decode_and_png_transcode() {
    for (name, color_type) in [
        ("test", 2),
        ("lossy_alpha4", 6),
        ("lossless_vec_1_0", 6),
        ("anim_offset", 6),
    ] {
        let bytes = fixture(name);
        let direct = decode(&bytes, MAX_EDGE, MAX_EDGE, MAX_ALLOC).unwrap();
        assert_eq!(
            crate::decode(&bytes, MAX_EDGE, MAX_EDGE, MAX_ALLOC).unwrap(),
            direct
        );
        // PNG color type 2 (RGB) for opaque lossy files, 6 (RGBA) otherwise.
        let png = crate::transcode_png(&bytes, MAX_EDGE, MAX_EDGE, MAX_ALLOC).unwrap();
        assert_eq!(png[25], color_type, "{name}");
        let back = crate::decode(&png, MAX_EDGE, MAX_EDGE, MAX_ALLOC).unwrap();
        assert_eq!(back, direct, "{name}");
    }
}

/// The RGBA samples of a `dwebp -pam` file.
fn read_pam(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let bytes = std::fs::read(path).ok()?;
    let end = bytes.windows(7).position(|w| w == b"ENDHDR\n")? + 7;
    let header = std::str::from_utf8(&bytes[..end]).ok()?;
    let field = |name: &str| -> Option<u32> {
        header
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.trim().parse().ok())
    };
    Some((field("WIDTH ")?, field("HEIGHT ")?, bytes[end..].to_vec()))
}

/// Compare every `*.webp` in `$WEBP_CORPUS` with the `dwebp -pam` output of
/// the same name in `$WEBP_REFS`, printing per-file results (see the
/// fixtures README).
#[test]
#[ignore = "needs a local corpus and dwebp outputs"]
fn corpus_matches_dwebp() {
    let (Some(corpus), Some(refs)) = (
        std::env::var_os("WEBP_CORPUS"),
        std::env::var_os("WEBP_REFS"),
    ) else {
        return;
    };
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&corpus)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "webp"))
        .collect();
    paths.sort();
    let (mut exact, mut total) = (0, 0);
    for path in paths {
        total += 1;
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let bytes = std::fs::read(&path).unwrap();
        let reference = read_pam(&PathBuf::from(&refs).join(format!("{stem}.pam")));
        let start = std::time::Instant::now();
        let ours = decode(&bytes, MAX_EDGE, MAX_EDGE, MAX_ALLOC);
        let elapsed = start.elapsed();
        if elapsed.as_millis() >= 20 {
            println!("{stem}: decoded in {elapsed:?}");
        }
        match (ours, reference) {
            (Ok(r), Some((w, h, rgba))) => {
                if (r.width, r.height) != (w, h) {
                    println!("{stem}: size {}x{} vs {w}x{h}", r.width, r.height);
                } else if r.rgba == rgba {
                    exact += 1;
                } else {
                    let diffs = r.rgba.iter().zip(&rgba).filter(|(a, b)| a != b).count();
                    let max = r.rgba.iter().zip(&rgba).map(|(a, b)| a.abs_diff(*b)).max();
                    println!("{stem}: {diffs} samples differ (max {max:?})");
                    let first = r.rgba.iter().zip(&rgba).position(|(a, b)| a != b).unwrap() / 4;
                    println!(
                        "  first diff pixel ({}, {})",
                        first % w as usize,
                        first / w as usize
                    );
                }
            }
            (Err(e), Some(_)) => println!("{stem}: we fail ({e}), dwebp decodes"),
            (Ok(_), None) => println!("{stem}: we decode, dwebp fails"),
            (Err(_), None) => exact += 1,
        }
    }
    println!("{exact}/{total} match dwebp exactly");
}

/// Report the fastest of five decodes of each file named in `$WEBP_BENCH`
/// (colon-separated paths).
#[test]
#[ignore = "benchmark; needs local files"]
fn bench_decode() {
    let Some(paths) = std::env::var_os("WEBP_BENCH") else {
        return;
    };
    for path in std::env::split_paths(&paths) {
        let bytes = std::fs::read(&path).unwrap();
        let best = (0..5)
            .map(|_| {
                let start = std::time::Instant::now();
                decode(&bytes, MAX_EDGE, MAX_EDGE, MAX_ALLOC).unwrap();
                start.elapsed()
            })
            .min()
            .unwrap();
        println!("{}: {best:?}", path.display());
    }
}
