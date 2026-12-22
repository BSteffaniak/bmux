use super::*;
use bmux_cpu_dispatch::testing::for_each_tier;
use std::fmt::Write as _;
use std::path::PathBuf;

const MAX_EDGE: u32 = 65535;
const MAX_OUTPUT: usize = 64 << 20;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/jpeg/fixtures")
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(fixtures().join(name)).unwrap()
}

/// `tools/codec-reference`'s `mutate`: one deterministic corruption per index.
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
    let pos = (next() % out.len() as u64) as usize;
    match kind {
        0 => out[pos] ^= 1 << (next() % 8),
        1 => out.truncate(pos),
        _ => out[pos] = next() as u8,
    }
    out
}

/// The record `codec-reference jpeg freeze` writes for one decode.
fn outcome(bytes: &[u8]) -> String {
    let Ok(decoder) = Decoder::new(bytes, MAX_EDGE, MAX_EDGE) else {
        return "header".into();
    };
    let (w, h, c) = (decoder.width(), decoder.height(), decoder.channels());
    if decoder.output_len() > MAX_OUTPUT {
        return "limit".into();
    }
    let mut samples = vec![0; decoder.output_len()];
    if decoder.decode_into(&mut samples).is_err() {
        return "decode".into();
    }
    let mut digest = String::new();
    for byte in &switchy_digest::sha256(&samples)[..8] {
        write!(digest, "{byte:02x}").unwrap();
    }
    format!("{w}\t{h}\t{c}\t{digest}")
}

/// Every fixture and its recorded corruptions decode exactly as zune-jpeg 0.5.15
/// did for bmux (frozen by `tools/codec-reference`): same dimensions, channels and
/// samples, and the same accepted/rejected split, on every CPU tier.
#[test]
fn matches_frozen_reference_outputs() {
    let expected = std::fs::read_to_string(fixtures().join("expected.tsv")).unwrap();
    let mut checked = 0;
    for line in expected.lines().filter(|l| !l.starts_with('#')) {
        let mut fields = line.splitn(3, '\t');
        let (name, mutation, record) = (
            fields.next().unwrap(),
            fields.next().unwrap(),
            fields.next().unwrap(),
        );
        let bytes = fixture(name);
        let bytes = match mutation {
            "-" => bytes,
            index => mutate(&bytes, index.parse().unwrap()),
        };
        for_each_tier(|tier| {
            assert_eq!(
                outcome(&bytes),
                record,
                "{name} mutation {mutation}, {tier}"
            );
        });
        checked += 1;
    }
    assert!(checked > 2000);
}

#[test]
fn baseline_and_progressive_encodings_of_one_image_agree() {
    for (baseline, progressive) in [
        ("base-420.jpg", "prog-420.jpg"),
        ("base-422.jpg", "prog-422.jpg"),
        ("base-444.jpg", "prog-444.jpg"),
        ("base-444.jpg", "prog-spectral.jpg"),
        ("base-420.jpg", "prog-420-restart.jpg"),
        ("base-420.jpg", "base-420-restart-row.jpg"),
        ("base-420.jpg", "motion-jpeg.jpg"),
        ("gray.jpg", "gray-prog.jpg"),
        ("cmyk.jpg", "cmyk-prog.jpg"),
    ] {
        assert_eq!(
            outcome(&fixture(baseline)),
            outcome(&fixture(progressive)),
            "{baseline} vs {progressive}"
        );
    }
}

#[test]
fn reports_geometry_and_channels_before_decoding() {
    for (name, channels) in [
        ("base-420.jpg", 3),
        ("gray.jpg", 1),
        ("cmyk.jpg", 3),
        ("rgb.jpg", 3),
    ] {
        let bytes = fixture(name);
        let decoder = Decoder::new(&bytes, 61, 37).unwrap();
        assert_eq!(
            (decoder.width(), decoder.height(), decoder.channels()),
            (61, 37, channels)
        );
        assert_eq!(decoder.output_len(), 61 * 37 * usize::from(channels));
    }
}

#[test]
fn enforces_dimension_limits_from_the_frame_header() {
    let bytes = fixture("base-420.jpg");
    assert!(Decoder::new(&bytes, 60, 37).is_err());
    assert!(Decoder::new(&bytes, 61, 36).is_err());
    assert!(Decoder::new(&bytes, 61, 37).is_ok());
}

/// A header may claim 65535x65535; reading it allocates nothing for the image,
/// and a buffer smaller than the claimed output is refused before decoding.
#[test]
fn huge_claimed_dimensions_cost_nothing_until_the_caller_allocates() {
    let mut bytes = fixture("base-420.jpg");
    let sof = bytes.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
    bytes[sof + 5..sof + 9].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
    let decoder = Decoder::new(&bytes, MAX_EDGE, MAX_EDGE).unwrap();
    assert_eq!(decoder.output_len(), 65535 * 65535 * 3);
    assert!(decoder.decode_into(&mut [0; 16]).is_err());
    assert!(Decoder::new(&bytes, 65534, MAX_EDGE).is_err());
}

#[test]
fn rejects_unsupported_and_malformed_files() {
    for name in [
        "arithmetic.jpg",
        "lossless.jpg",
        "precision-12.jpg",
        "adobe-bad-transform.jpg",
        "trunc-header.jpg",
        "garbage.jpg",
        "soi-only.jpg",
        "eoi-first.jpg",
    ] {
        assert!(
            Decoder::new(&fixture(name), MAX_EDGE, MAX_EDGE).is_err(),
            "{name}"
        );
    }
    for bytes in [&b""[..], b"\xff", b"\xff\xd8\xff", b"\x89PNG\r\n\x1a\n"] {
        assert!(Decoder::new(bytes, MAX_EDGE, MAX_EDGE).is_err());
    }
}

/// Damaged data never panics; whatever a damaged stream does not reach is mid-gray.
/// (`codec-reference jpeg compare` checks every prefix of every fixture against the
/// reference, in release; this samples them.)
#[test]
fn truncated_files_decode_or_fail_cleanly() {
    for name in [
        "base-420.jpg",
        "prog-420.jpg",
        "base-separate-scans.jpg",
        "cmyk-prog.jpg",
    ] {
        let bytes = fixture(name);
        for end in (0..bytes.len()).step_by(7) {
            outcome(&bytes[..end]);
        }
    }
    let bytes = fixture("trunc-scan-early.jpg");
    let decoder = Decoder::new(&bytes, MAX_EDGE, MAX_EDGE).unwrap();
    let mut samples = vec![0; decoder.output_len()];
    decoder.decode_into(&mut samples).unwrap();
    assert!(samples.ends_with(&[128; 61 * 3 * 8]));
}

/// Compounding corruptions (beyond the frozen set) of every fixture never panic.
/// (`codec-reference jpeg compare DIR 3000` checks 3000 per fixture against the
/// reference, in release; this keeps a sample in the suite.)
#[test]
fn compounding_corruptions_never_panic() {
    for entry in std::fs::read_dir(fixtures()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "jpg") {
            continue;
        }
        let original = std::fs::read(&path).unwrap();
        let mut bytes = original.clone();
        for index in 0..40 {
            bytes = mutate(&bytes, index);
            if bytes.len() < original.len() / 2 {
                bytes.clone_from(&original);
            }
            outcome(&bytes);
        }
    }
}

/// Adversarial sampling factors: every combination the frame header accepts.
#[test]
fn every_accepted_sampling_combination_decodes_without_panicking() {
    let bytes = fixture("base-444.jpg");
    let sof = bytes.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
    let factors = [
        0x11, 0x12, 0x13, 0x14, 0x21, 0x22, 0x23, 0x24, 0x41, 0x42, 0x43, 0x44,
    ];
    for &a in &factors {
        for &b in &factors {
            for &c in &[0x11, 0x22, 0x41, 0x14] {
                let mut variant = bytes.clone();
                for (component, factor) in [a, b, c].into_iter().enumerate() {
                    variant[sof + 11 + 3 * component] = factor;
                }
                outcome(&variant);
            }
        }
    }
}
