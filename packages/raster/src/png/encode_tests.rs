//! The encoder against the decoder: every color type, bit depth, palette and transparency,
//! the vendored PngSuite images, compression levels, reduction and determinism.

use super::tests::assemble;
use super::*;

fn fixtures() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/png/fixtures/pngsuite")
}

/// Deterministic pseudo-random bytes.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn rgba(bytes: &[u8]) -> Vec<u8> {
    decode_png(bytes, u32::MAX, u32::MAX, 1 << 28, || false)
        .unwrap()
        .rgba
}

fn ihdr(png: &[u8]) -> (u8, u8) {
    (png[24], png[25])
}

/// Packed sample rows for `spec`: smooth runs and noise, palette indices kept in range.
fn sample_rows(spec: &ImageSpec<'_>, width: u32, height: u32) -> Vec<u8> {
    let row = spec.row_bytes(width).unwrap();
    let mut data = noise(
        row * height as usize,
        u64::from(width) * 31 + u64::from(height),
    );
    for (y, line) in data.chunks_exact_mut(row).enumerate() {
        if y % 3 == 0 {
            // A flat row, then one equal to it, exercising Up and Sub.
            line.fill(0x5a);
        }
    }
    if spec.color == ColorType::Indexed {
        let entries = spec.palette.len();
        let per_byte = 8 / usize::from(spec.bit_depth);
        let mask = (1_u16 << spec.bit_depth) - 1;
        for line in data.chunks_exact_mut(row) {
            for byte in line.iter_mut() {
                let mut packed = 0_u8;
                for i in 0..per_byte {
                    let shift = 8 - usize::from(spec.bit_depth) * (i + 1);
                    let index = (u16::from(*byte >> shift) & mask) as usize % entries;
                    packed |= (index as u8) << shift;
                }
                *byte = packed;
            }
        }
    }
    data
}

/// The same image written independently: unfiltered scanlines and the test helper's zlib.
fn reference(spec: &ImageSpec<'_>, width: u32, height: u32, samples: &[u8]) -> Vec<u8> {
    let row = spec.row_bytes(width).unwrap();
    let mut scanlines = Vec::new();
    for line in samples.chunks_exact(row) {
        scanlines.push(0);
        scanlines.extend_from_slice(line);
    }
    let mut chunks: Vec<(&[u8; 4], Vec<u8>)> = Vec::new();
    if !spec.palette.is_empty() {
        chunks.push((b"PLTE", spec.palette.as_flattened().to_vec()));
    }
    if !spec.palette_alpha.is_empty() {
        chunks.push((b"tRNS", spec.palette_alpha.to_vec()));
    }
    if let Some(key) = spec.transparent {
        let n = if spec.color == ColorType::Gray { 1 } else { 3 };
        chunks.push((
            b"tRNS",
            key[..n].iter().flat_map(|v| v.to_be_bytes()).collect(),
        ));
    }
    let chunks: Vec<(&[u8; 4], &[u8])> = chunks.iter().map(|(k, d)| (*k, d.as_slice())).collect();
    assemble(
        (width, height, spec.bit_depth, spec.color.code(), 0),
        &chunks,
        &scanlines,
    )
}

#[test]
fn every_color_type_and_bit_depth_round_trips() {
    let palette: Vec<[u8; 3]> = (0..=255_u8).map(|i| [i, 255 - i, i / 2]).collect();
    let alpha: Vec<u8> = (0..40).map(|i| i * 6).collect();
    let cases: Vec<ImageSpec<'_>> = vec![
        ImageSpec::new(ColorType::Gray, 1),
        ImageSpec::new(ColorType::Gray, 2),
        ImageSpec::new(ColorType::Gray, 4),
        ImageSpec::new(ColorType::Gray, 8),
        ImageSpec::new(ColorType::Gray, 16),
        ImageSpec {
            transparent: Some([1, 0, 0]),
            ..ImageSpec::new(ColorType::Gray, 2)
        },
        ImageSpec {
            transparent: Some([0x5a5a, 0, 0]),
            ..ImageSpec::new(ColorType::Gray, 16)
        },
        ImageSpec::new(ColorType::Rgb, 8),
        ImageSpec::new(ColorType::Rgb, 16),
        ImageSpec {
            transparent: Some([0x5a, 0x5a, 0x5a]),
            ..ImageSpec::new(ColorType::Rgb, 8)
        },
        ImageSpec {
            palette: &palette[..7],
            ..ImageSpec::new(ColorType::Rgb, 8)
        },
        ImageSpec::new(ColorType::GrayAlpha, 8),
        ImageSpec::new(ColorType::GrayAlpha, 16),
        ImageSpec::new(ColorType::Rgba, 8),
        ImageSpec::new(ColorType::Rgba, 16),
        ImageSpec {
            palette: &palette[..2],
            palette_alpha: &alpha[..1],
            ..ImageSpec::new(ColorType::Indexed, 1)
        },
        ImageSpec {
            palette: &palette[..3],
            ..ImageSpec::new(ColorType::Indexed, 2)
        },
        ImageSpec {
            palette: &palette[..16],
            palette_alpha: &alpha[..16],
            ..ImageSpec::new(ColorType::Indexed, 4)
        },
        ImageSpec {
            palette: &palette,
            palette_alpha: &alpha,
            ..ImageSpec::new(ColorType::Indexed, 8)
        },
    ];
    for spec in &cases {
        // Widths that end rows mid-byte at every sub-byte depth.
        for (width, height) in [(1, 1), (3, 2), (13, 7), (64, 9)] {
            let samples = sample_rows(spec, width, height);
            for compression in [
                Compression::Stored,
                Compression::Fast,
                Compression::Balanced,
                Compression::Best,
            ] {
                let png = encode_image(width, height, spec, &samples, compression).unwrap();
                assert_eq!(ihdr(&png), (spec.bit_depth, spec.color.code()));
                let expected = reference(spec, width, height, &samples);
                assert_eq!(
                    rgba(&png),
                    rgba(&expected),
                    "{spec:?} {width}x{height} {compression:?}"
                );
                let ours = decoder(&png);
                let theirs = decoder(&expected);
                assert_eq!(ours.layout(), theirs.layout());
                assert_eq!(
                    read_frame(&ours, 1 << 28, 0, || false).unwrap(),
                    read_frame(&theirs, 1 << 28, 0, || false).unwrap()
                );
            }
        }
    }
}

fn decoder(bytes: &[u8]) -> Decoder<'_> {
    open(bytes, u32::MAX, u32::MAX, 1 << 28).unwrap()
}

#[test]
fn rejects_invalid_specs() {
    let palette = [[0_u8; 3]; 5];
    for spec in [
        ImageSpec::new(ColorType::Rgb, 4),
        ImageSpec::new(ColorType::Indexed, 16),
        ImageSpec::new(ColorType::Gray, 3),
        // Indexed without a palette, or with more entries than the depth addresses.
        ImageSpec::new(ColorType::Indexed, 8),
        ImageSpec {
            palette: &palette,
            ..ImageSpec::new(ColorType::Indexed, 2)
        },
        ImageSpec {
            palette: &palette[..2],
            palette_alpha: &[0, 0, 0],
            ..ImageSpec::new(ColorType::Indexed, 2)
        },
        ImageSpec {
            transparent: Some([4, 0, 0]),
            ..ImageSpec::new(ColorType::Gray, 2)
        },
        ImageSpec {
            transparent: Some([0, 0, 0]),
            ..ImageSpec::new(ColorType::Rgba, 8)
        },
        ImageSpec {
            palette: &palette,
            ..ImageSpec::new(ColorType::Gray, 8)
        },
    ] {
        let row = spec.row_bytes(4).unwrap();
        assert_eq!(
            encode_image(4, 1, &spec, &vec![0; row], Compression::Fast),
            Err(EncodeError::Format),
            "{spec:?}"
        );
    }
    let gray = ImageSpec::new(ColorType::Gray, 1);
    assert_eq!(
        encode_image(9, 1, &gray, &[0], Compression::Fast),
        Err(EncodeError::Length)
    );
    assert_eq!(
        encode_image(0, 1, &gray, &[], Compression::Fast),
        Err(EncodeError::Dimensions)
    );
}

/// Every valid PngSuite image, decoded and encoded again in its native layout (sixteen-bit
/// samples kept) and as RGBA8, reduced or not, at each compression.
#[test]
fn pngsuite_images_round_trip() {
    let mut count = 0;
    let mut entries: Vec<_> = std::fs::read_dir(fixtures())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "png"))
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        // `x*` files are deliberately corrupt.
        if name.starts_with('x') {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let Ok(source) = open(&bytes, u32::MAX, u32::MAX, 1 << 28) else {
            continue;
        };
        let Header { width, height, .. } = *source.header();
        let layout = source.layout();
        let native = read_frame(&source, 1 << 28, 0, || false).unwrap();
        let pixels = rgba(&bytes);
        for compression in [Compression::Fast, Compression::Best] {
            let png = encode(width, height, layout, &native, compression).unwrap();
            let again = decoder(&png);
            assert_eq!(again.layout(), layout, "{name}");
            assert_eq!(
                read_frame(&again, 1 << 28, 0, || false).unwrap(),
                native,
                "{name}"
            );
            let png = encode_png(width, height, 4, &pixels).unwrap();
            assert_eq!(rgba(&png), pixels, "{name}");
            let png = encode_rgba8_reduced(width, height, &pixels, compression).unwrap();
            assert_eq!(rgba(&png), pixels, "{name} reduced");
        }
        count += 1;
    }
    assert!(count > 150, "only {count} PngSuite images");
}

#[test]
fn reduction_picks_the_smallest_exact_form() {
    let (w, h) = (16_u32, 4_u32);
    let paint = |f: &dyn Fn(u32, u32) -> [u8; 4]| -> Vec<u8> {
        (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| f(x, y)))
            .collect()
    };
    let cases: [(&str, Vec<u8>, (u8, u8)); 5] = [
        // Black and white: one-bit gray, no palette.
        (
            "bilevel",
            paint(&|x, _| if x % 2 == 0 { [0, 0, 0, 255] } else { [255; 4] }),
            (1, 0),
        ),
        // Four gray levels a two-bit sample holds exactly.
        (
            "gray2",
            paint(&|x, _| {
                [
                    (x % 4 * 85) as u8,
                    (x % 4 * 85) as u8,
                    (x % 4 * 85) as u8,
                    255,
                ]
            }),
            (2, 0),
        ),
        (
            "colors3",
            paint(&|x, _| [(x % 3) as u8 * 100, 7, 9, 255]),
            (2, 3),
        ),
        (
            "translucent16",
            paint(&|x, _| [x as u8, 1, 2, if x < 3 { 0 } else { 255 }]),
            (4, 3),
        ),
        // Many grays (but over 256 colors would be needed for a palette to fail): gray8.
        (
            "gray-many",
            paint(&|x, y| {
                let v = (x * 16 + y * 3) as u8;
                [v, v, v, 255]
            }),
            (8, 0),
        ),
    ];
    for (name, pixels, expected) in cases {
        let png = encode_rgba8_reduced(w, h, &pixels, Compression::Fast).unwrap();
        assert_eq!(ihdr(&png), expected, "{name}");
        assert_eq!(rgba(&png), pixels, "{name}");
    }
    // Over 256 colors: RGB when opaque, else RGBA.
    let noisy = noise(32 * 16 * 4, 3);
    let opaque: Vec<u8> = noisy
        .chunks(4)
        .flat_map(|p| [p[0], p[1], p[2], 255])
        .collect();
    for (pixels, expected) in [(opaque, (8, 2)), (noisy, (8, 6))] {
        let png = encode_rgba8_reduced(32, 16, &pixels, Compression::Fast).unwrap();
        assert_eq!(ihdr(&png), expected);
        assert_eq!(rgba(&png), pixels);
    }
    // Over 256 colors, gray: eight-bit gray; with alpha: gray-alpha.
    let ramp: Vec<u8> = (0..512_u32)
        .flat_map(|i| {
            [
                (i / 2) as u8,
                (i / 2) as u8,
                (i / 2) as u8,
                (i % 2) as u8 * 255,
            ]
        })
        .collect();
    let png = encode_rgba8_reduced(512, 1, &ramp, Compression::Fast).unwrap();
    assert_eq!(ihdr(&png), (8, 4));
    assert_eq!(rgba(&png), ramp);
    // Translucent palette entries come first, so tRNS covers only them.
    let pixels = paint(&|x, _| {
        if x == 5 {
            [9, 9, 9, 128]
        } else {
            [x as u8, 0, 0, 255]
        }
    });
    let png = encode_rgba8_reduced(w, h, &pixels, Compression::Fast).unwrap();
    let trns = png.windows(4).position(|c| c == b"tRNS").unwrap();
    assert_eq!(&png[trns - 4..trns], &1_u32.to_be_bytes());
    assert_eq!(png[trns + 4], 128);
}

#[test]
fn incompressible_data_is_stored() {
    let layout = Layout {
        color: ColorType::Rgba,
        sixteen_bit: false,
    };
    let data = noise(64 * 64 * 4, 9);
    let fast = encode(64, 64, layout, &data, Compression::Fast).unwrap();
    let stored = encode(64, 64, layout, &data, Compression::Stored).unwrap();
    assert!(fast.len() <= stored.len());
    assert_eq!(rgba(&fast), data);
    assert_eq!(rgba(&stored), data);
}

#[test]
fn compression_levels_follow_zlib() {
    assert_eq!(Compression::from_level(0), Compression::Stored);
    assert_eq!(Compression::from_level(1), Compression::Fast);
    assert_eq!(Compression::from_level(6), Compression::Balanced);
    assert_eq!(Compression::from_level(9), Compression::Best);
}

/// Encoding is a pure function of its input: the same bytes every run, on every machine
/// (digests frozen from this encoder).
#[test]
fn output_is_byte_for_byte_deterministic() {
    let mut pixels = Vec::new();
    for y in 0..48_u32 {
        for x in 0..64_u32 {
            pixels.extend_from_slice(&[(x * 4) as u8, (y * 5) as u8, ((x ^ y) * 3) as u8, 255]);
        }
    }
    let layout = Layout {
        color: ColorType::Rgba,
        sixteen_bit: false,
    };
    let mut digests = Vec::new();
    for compression in [
        Compression::Stored,
        Compression::Fast,
        Compression::Balanced,
        Compression::Best,
    ] {
        let first = encode(64, 48, layout, &pixels, compression).unwrap();
        assert_eq!(first, encode(64, 48, layout, &pixels, compression).unwrap());
        digests.push(switchy_digest::sha256_hex(&first)[..16].to_owned());
    }
    let reduced = encode_rgba8_reduced(64, 48, &pixels, Compression::Fast).unwrap();
    digests.push(switchy_digest::sha256_hex(&reduced)[..16].to_owned());
    assert_eq!(
        digests,
        [
            "98b7b32a001b908a",
            "ea8ca99f99aefacd",
            "14005f7fb69d950c",
            "060ca314a8c667f0",
            "93d937a7519714ca"
        ]
    );
}

#[test]
fn row_encoder_streams_bounded_idat_chunks() {
    let layout = Layout {
        color: ColorType::Rgb,
        sixteen_bit: false,
    };
    let data = noise(32 * 32 * 3, 5);
    let mut out = Vec::new();
    let mut encoder = RowEncoder::new(32, 32, layout, Compression::Fast, 100, &mut out).unwrap();
    for row in data.as_chunks::<96>().0 {
        encoder.write_row(row, &mut out).unwrap();
    }
    assert_eq!(
        encoder.write_row(&data[..96], &mut out),
        Err(EncodeError::Length)
    );
    encoder.finish(&mut out).unwrap();
    let mut pos = 8;
    let mut idats = 0;
    while pos < out.len() {
        let len = u32::from_be_bytes(out[pos..pos + 4].try_into().unwrap()) as usize;
        if &out[pos + 4..pos + 8] == b"IDAT" {
            assert!(len <= 100);
            idats += 1;
        }
        pos += len + 12;
    }
    assert!(idats > 1);
    let decoded = rgba(&out);
    let expected: Vec<u8> = data
        .chunks(3)
        .flat_map(|p| [p[0], p[1], p[2], 255])
        .collect();
    assert_eq!(decoded, expected);
}
