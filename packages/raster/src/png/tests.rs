use super::*;
use switchy_deflate::checksum::crc32;

/// A PNG from raw parts: IHDR fields, extra chunks before the image data, and scanlines
/// (each with its filter byte).
pub(crate) fn assemble(
    (width, height, depth, color, interlace): (u32, u32, u8, u8, u8),
    chunks: &[(&[u8; 4], &[u8])],
    scanlines: &[u8],
) -> Vec<u8> {
    let mut out = SIGNATURE.to_vec();
    let mut put = |kind: &[u8; 4], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc32(&body).to_be_bytes());
    };
    let mut header = width.to_be_bytes().to_vec();
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[depth, color, 0, 0, interlace]);
    put(b"IHDR", &header);
    for (kind, data) in chunks {
        put(kind, data);
    }
    let zlib = switchy_deflate::compress(
        switchy_deflate::Format::Zlib,
        switchy_deflate::Level::Fast,
        scanlines,
    );
    put(b"IDAT", &zlib);
    put(b"IEND", &[]);
    out
}

fn decoder(bytes: &[u8]) -> Decoder<'_> {
    open(bytes, u32::MAX, u32::MAX, 1 << 20).unwrap()
}

fn samples(bytes: &[u8]) -> Vec<u8> {
    read_frame(&decoder(bytes), 1 << 20, 0, || false).unwrap()
}

#[test]
fn dimensions_needs_decoder_info_but_not_a_complete_frame() {
    let png = encode_png(32, 1024, 1, &vec![0; 32768]).unwrap();
    let start = png.windows(4).position(|b| b == b"IDAT").unwrap();
    let partial = &png[..start + 4];
    assert_eq!(png_dimensions(partial, 32767).unwrap(), (32, 1024));
    assert!(png_dimensions(&png[..33], 32767).is_err());
    assert!(png_dimensions(&png, 0).is_err());
    assert!(transcode_native_png(partial, 32, 1024, 1 << 20).is_err());
    assert!(transcode_native_png(&png, 32, 1024, 32767).is_err());
    assert!(transcode_native_png(&png, 32, 1024, 32768).is_ok());
}

#[test]
fn transcode_preserves_native_depth_and_samples_but_not_source_metadata() {
    let samples_in = [0, 99, 255, 123, 7, 55, 3, 11];
    let mut scanline = vec![0];
    scanline.extend_from_slice(&samples_in);
    let png = assemble((2, 1, 16, 4, 0), &[(b"sRGB", &[0])], &scanline);
    assert!(png.windows(4).any(|w| w == b"sRGB"));
    let output = transcode_native_png(&png, 2, 1, 1 << 20).unwrap();
    assert!(!output.windows(4).any(|w| w == b"sRGB"));
    let decoded = decoder(&output);
    assert_eq!(
        decoded.layout(),
        Layout {
            color: ColorType::GrayAlpha,
            sixteen_bit: true
        }
    );
    assert_eq!(samples(&output), samples_in);
}

#[test]
fn roundtrip_each_channel_layout() {
    for (channels, data, expected) in [
        (1, vec![9, 3], vec![9, 9, 9, 255, 3, 3, 3, 255]),
        (2, vec![9, 10, 3, 4], vec![9, 9, 9, 10, 3, 3, 3, 4]),
        (3, vec![1, 2, 3, 4, 5, 6], vec![1, 2, 3, 255, 4, 5, 6, 255]),
        (
            4,
            vec![1, 2, 3, 4, 5, 6, 7, 8],
            vec![1, 2, 3, 4, 5, 6, 7, 8],
        ),
    ] {
        let png = encode_png(2, 1, channels, &data).unwrap();
        let raster = decode_png(&png, 2, 1, 1024 * 1024, || false).unwrap();
        assert_eq!((raster.width, raster.height), (2, 1));
        assert_eq!(raster.rgba, expected);
    }
}

#[test]
fn rounds_sixteen_bit_gray_and_alpha() {
    let layout = Layout {
        color: ColorType::GrayAlpha,
        sixteen_bit: true,
    };
    let png = encode(
        2,
        1,
        layout,
        &[0, 129, 255, 0, 0, 128, 255, 255],
        Compression::Fast,
    )
    .unwrap();
    assert_eq!(
        decode_png(&png, 2, 1, 1 << 20, || false).unwrap().rgba,
        [1, 1, 1, 254, 0, 0, 0, 255]
    );
}

#[test]
fn expands_packed_palette_and_transparency() {
    let png = assemble(
        (2, 1, 1, 3, 0),
        &[(b"PLTE", &[1, 2, 3, 4, 5, 6]), (b"tRNS", &[7])],
        &[0, 0x40],
    );
    assert_eq!(
        decode_png(&png, 2, 1, 1 << 20, || false).unwrap().rgba,
        [1, 2, 3, 7, 4, 5, 6, 255]
    );
}

#[test]
fn checks_dimensions_frame_data_and_allocation_before_conversion() {
    let png = encode_png(32, 1024, 1, &vec![0; 32768]).unwrap();
    validate_png(&png, 32, 1024, 32768).unwrap();
    assert!(validate_png(&png, 32, 1024, 32767).is_err());
    assert!(validate_png(&png, 33, 1024, 1 << 20).is_err());
    assert!(decode_png(&png, 31, 1024, 1 << 20, || false).is_err());
    assert!(decode_png(&png, 32, 1024, 32768, || false).is_err());
    let idat = png.windows(4).position(|b| b == b"IDAT").unwrap();
    assert!(validate_png(&png[..idat + 5], 32, 1024, 32768).is_err());
    assert!(encode_png(1, 1, 0, &[]).is_err());
    assert!(encode_png(1, 1, 3, &[0; 4]).is_err());
    assert!(encode_png(u32::MAX, u32::MAX, 4, &[]).is_err());
}

/// Differential checks against outcomes frozen from png 0.18.1 (`tools/codec-reference`,
/// `png freeze`): every fixture (PngSuite, encoder-made and hand-built) and deterministic
/// corruptions of each, through every decode path BMUX has.
mod reference {
    use super::super::*;

    const DIGEST: usize = 16;
    const BUDGETS: [u64; 6] = [0, 100, 300, 1000, 5000, 1 << 20];

    fn fixtures() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/png/fixtures")
    }

    fn digest(data: &[u8]) -> String {
        switchy_digest::sha256_hex(data)[..DIGEST].to_owned()
    }

    /// `tools/codec-reference`'s `mutate`.
    pub(crate) fn mutate(data: &[u8], index: u64) -> Vec<u8> {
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

    fn show<T>(result: Result<T, String>, f: impl FnOnce(T) -> String) -> String {
        result.map_or_else(|_| "error".to_owned(), f)
    }

    fn layout_name(layout: Layout) -> String {
        let color = match layout.color {
            ColorType::Gray => "Grayscale",
            ColorType::GrayAlpha => "GrayscaleAlpha",
            ColorType::Rgb => "Rgb",
            ColorType::Rgba => "Rgba",
            ColorType::Indexed => "Indexed",
        };
        format!("{color}/{}", if layout.sixteen_bit { 16 } else { 8 })
    }

    fn compositor(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
        let options = Options {
            max_width: 4096,
            max_height: 4096,
            budget: 1 << 26,
            text: false,
            icc_profile: false,
        };
        let decoder = Decoder::new(bytes, &options).map_err(|e| e.to_string())?;
        let mut out = vec![0; decoder.output_len().ok_or("too large")?];
        decoder
            .decode_into(&mut out, || false)
            .map_err(|e| e.to_string())?;
        Ok((decoder.header().width, decoder.header().height, out))
    }

    fn record(bytes: &[u8]) -> String {
        let pixels = |(w, h, data): (u32, u32, Vec<u8>)| format!("{w}x{h}:{}", digest(&data));
        let rgba = show(
            decode_png(bytes, u32::MAX, u32::MAX, 1 << 26, || false)
                .map(|r| (r.width, r.height, r.rgba)),
            pixels,
        );
        let native = show(
            open(bytes, u32::MAX, u32::MAX, 1 << 26)
                .and_then(|d| read_frame(&d, 1 << 26, 0, || false).map(|s| (d.layout(), s))),
            |(layout, s)| format!("{}:{}", layout_name(layout), digest(&s)),
        );
        let budgets: Vec<String> = BUDGETS
            .iter()
            .map(|&budget| show(png_dimensions(bytes, budget), |(w, h)| format!("{w}x{h}")))
            .collect();
        let compositor = show(compositor(bytes), pixels);
        format!("{rgba}\t{native}\t{}\t{compositor}", budgets.join(","))
    }

    /// The reference panicked on palettes that are not whole entries; those are errors here.
    fn agrees(expected: &str, actual: &str) -> bool {
        expected.split('\t').zip(actual.split('\t')).all(|(e, a)| {
            e.split(',')
                .zip(a.split(','))
                .all(|(e, a)| e == a || (e == "panic" && a == "error"))
        })
    }

    fn check(table: &str, input: impl Fn(&str, Option<u64>) -> Vec<u8>) {
        let mut mismatches = Vec::new();
        let mut cases = 0;
        for line in std::fs::read_to_string(fixtures().join(table))
            .unwrap()
            .lines()
        {
            let mut fields = line.split('\t');
            let name = fields.next().unwrap();
            let index = (table == "mutations.tsv").then(|| fields.next().unwrap().parse().unwrap());
            let expected: Vec<&str> = fields.collect();
            let expected = expected.join("\t");
            let actual = record(&input(name, index));
            if !agrees(&expected, &actual) {
                mismatches.push(format!(
                    "{name} {index:?}\n  reference {expected}\n  ours      {actual}"
                ));
            }
            cases += 1;
        }
        assert!(cases > 200, "{table} has only {cases} cases");
        assert!(
            mismatches.is_empty(),
            "{} of {cases} differ:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }

    /// Strips of any height hold the same pixels as a whole decode, which fails for the same
    /// files, and for the same reason.
    fn strips_agree(name: &str, bytes: &[u8]) {
        let limits = |rows: u64| [1 << 20, 5000 + rows];
        for (rows, max_alloc) in [1_usize, 3, 1000]
            .into_iter()
            .flat_map(|rows| limits(rows as u64).map(|limit| (rows, limit)))
        {
            let whole = decode_png(bytes, 1024, 1024, max_alloc, || false);
            let width = png_dimensions(bytes, 1 << 20).map_or(64, |(width, _)| width as usize);
            if width > 1024 {
                continue;
            }
            let mut strip = vec![0x5a; rows * width * 4];
            let mut strips = Vec::new();
            let result = decode_png_strips(
                bytes,
                (1024, 1024),
                max_alloc,
                &mut strip,
                || false,
                |first, pixels| {
                    assert_eq!(first as usize * width * 4, strips.len(), "{name}");
                    strips.extend_from_slice(pixels);
                },
            );
            match (whole, result) {
                (Ok(raster), result) => {
                    assert_eq!(result, Ok(()), "{name}, {rows} rows");
                    assert!(strips == raster.rgba, "{name}, {rows} rows: pixels differ");
                }
                (Err(expected), result) => assert_eq!(result, Err(expected), "{name}"),
            }
        }
    }

    #[test]
    fn strips_are_the_rows_of_a_whole_decode() {
        let mut decoded = 0;
        for line in std::fs::read_to_string(fixtures().join("expected.tsv"))
            .unwrap()
            .lines()
        {
            let name = line.split('\t').next().unwrap();
            let bytes = std::fs::read(fixtures().join(name)).unwrap();
            decoded += usize::from(decode_png(&bytes, 1024, 1024, 1 << 20, || false).is_ok());
            strips_agree(name, &bytes);
            for index in 0..40 {
                strips_agree(&format!("{name} mutated {index}"), &mutate(&bytes, index));
            }
        }
        assert!(decoded > 100, "only {decoded} fixtures decode");
    }

    /// Every depth, colour type and interlacing of the fixtures, in regions at each edge and
    /// inside.
    #[test]
    fn a_region_holds_the_pixels_of_a_whole_decode() {
        let mut compared = 0;
        for line in std::fs::read_to_string(fixtures().join("expected.tsv"))
            .unwrap()
            .lines()
        {
            let name = line.split('\t').next().unwrap();
            let bytes = std::fs::read(fixtures().join(name)).unwrap();
            let Ok(whole) = decode_png(&bytes, 1024, 1024, 1 << 20, || false) else {
                continue;
            };
            let (width, height) = (whole.width, whole.height);
            for (x, y, w, h) in [
                (0, 0, width, height),
                (width / 3, height / 3, width.div_ceil(3), height.div_ceil(3)),
                (width - 1, height - 1, 1, 1),
                (0, height / 2, width, 1),
                (width / 2, 0, 1, height),
            ] {
                let region = Region {
                    x,
                    y,
                    width: w,
                    height: h,
                };
                let expected: Vec<u8> = (y..y + h)
                    .flat_map(|row| {
                        let start = (row * width + x) as usize * 4;
                        whole.rgba[start..start + w as usize * 4].to_vec()
                    })
                    .collect();
                let decoded = decode_png_region(&bytes, region, 1 << 20);
                assert!(decoded == Ok(expected), "{name}: {region:?} differs");
                compared += 1;
            }
        }
        assert!(compared > 500, "only {compared} regions compared");
    }

    #[test]
    fn a_region_outside_the_image_or_the_limit_is_refused() {
        let png = encode_png(8, 8, 4, &[7; 256]).unwrap();
        let region = |x, y, width, height| Region {
            x,
            y,
            width,
            height,
        };
        for outside in [
            region(8, 0, 1, 1),
            region(1, 0, 8, 1),
            region(0, 1, 1, 8),
            region(u32::MAX, 0, 2, 1),
            region(0, 0, 0, 1),
        ] {
            assert!(decode_png_region(&png, outside, 1 << 20).is_err());
        }
        assert!(decode_png_region(&png, region(0, 0, 8, 8), 255).is_err());
        assert!(decode_png_region(&png, region(0, 0, 8, 8), 256).is_ok());
    }

    #[test]
    fn strips_need_room_for_a_row_and_stop_when_cancelled() {
        let png = encode_png(8, 8, 4, &[7; 256]).unwrap();
        let decode = |strip: &mut [u8], polls: usize| {
            let (mut polled, mut given) = (0, 0);
            let result = decode_png_strips(
                &png,
                (8, 8),
                1 << 20,
                strip,
                || {
                    polled += 1;
                    polled > polls
                },
                |_, _| given += 1,
            );
            (result.is_ok(), given)
        };
        assert_eq!(decode(&mut [0; 31], 99), (false, 0));
        assert_eq!(decode(&mut [0; 64], 99), (true, 4));
        assert_eq!(decode(&mut [0; 64], 5), (false, 2));
    }

    #[test]
    fn fixtures_decode_like_the_reference() {
        check("expected.tsv", |name, _| {
            std::fs::read(fixtures().join(name)).unwrap()
        });
    }

    #[test]
    fn corrupted_fixtures_decode_like_the_reference() {
        check("mutations.tsv", |name, index| {
            mutate(
                &std::fs::read(fixtures().join(name)).unwrap(),
                index.unwrap(),
            )
        });
    }
}

/// Opaque pixels lose their alpha channel and nothing else; one that is not keeps them all.
#[test]
fn opaque_rgba_is_encoded_as_rgb() {
    let mut pixels: Vec<u8> = (0..40_u32 * 30)
        .flat_map(|at| [at.to_le_bytes()[0], at.to_le_bytes()[1], 7, 255])
        .collect();
    for (alpha, channels) in [(255, 3), (254, 4)] {
        *pixels.last_mut().unwrap() = alpha;
        let png = super::encode_rgba_png(40, 30, &pixels).unwrap();
        assert_eq!(png, {
            let kept: Vec<u8> = (pixels.chunks(4))
                .flat_map(|pixel| pixel[..channels].to_vec())
                .collect();
            super::encode_png(40, 30, u8::try_from(channels).unwrap(), &kept).unwrap()
        });
        assert_eq!(crate::decode(&png, 40, 30, 1 << 20).unwrap().rgba, pixels);
    }
    assert!(super::encode_rgba_png(40, 30, &pixels[..pixels.len() - 4]).is_err());
    assert!(super::encode_rgba_png(40, 30, &pixels[1..]).is_err());
    assert!(super::encode_rgba_png(0, 0, &[]).is_err());
}

#[test]
fn a_cancelled_decode_stops_at_the_next_row() {
    for sixteen_bit in [false, true] {
        let layout = Layout {
            color: ColorType::Rgb,
            sixteen_bit,
        };
        let samples = vec![7; 4 * 9 * layout.bytes_per_pixel()];
        let png = encode(4, 9, layout, &samples, Compression::Fast).unwrap();
        let decode = |stop: usize| {
            let mut asked = 0;
            let result = crate::decode_cancellable(&png, 4, 9, 1 << 20, || {
                asked += 1;
                asked >= stop
            });
            (result, asked)
        };
        let (whole, rows) = decode(usize::MAX);
        assert_eq!(whole, crate::decode(&png, 4, 9, 1 << 20));
        assert_eq!(rows, 9);
        for stop in 1..=rows {
            let (result, asked) = decode(stop);
            assert!(result.is_err());
            assert_eq!(asked, stop);
        }
    }
}

#[test]
fn a_png_is_opaque_by_its_header_or_its_pixels() {
    let max = 1 << 24;
    assert!(is_opaque_png(&encode_png(3, 2, 3, &[9; 18]).unwrap(), max));
    assert!(is_opaque_png(&encode_png(3, 2, 1, &[9; 6]).unwrap(), max));
    // Many strips; the one pixel that is not opaque is the last.
    let mut rgba = vec![255; 300 * 400 * 4];
    assert!(is_opaque_png(
        &encode_rgba_png(300, 400, &rgba).unwrap(),
        max
    ));
    *rgba.last_mut().unwrap() = 254;
    assert!(!is_opaque_png(
        &encode_rgba_png(300, 400, &rgba).unwrap(),
        max
    ));
    // A colour that is transparent, one that cannot be read, and one over the limit.
    let keyed = assemble(
        (1, 1, 8, 2, 0),
        &[(b"tRNS", &[0, 1, 0, 2, 0, 3])],
        &[0, 1, 2, 3],
    );
    assert!(!is_opaque_png(&keyed, max));
    assert!(!is_opaque_png(b"no PNG", max));
    let opaque = assemble((1, 2, 8, 6, 0), &[], &[0, 1, 2, 3, 255, 0, 1, 2, 3, 255]);
    assert!(is_opaque_png(&opaque, max));
    assert!(!is_opaque_png(&opaque, 7));
}
