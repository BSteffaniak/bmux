//! PNG reference outputs from png 0.18.1, used exactly as bmux_raster and bmux_image used it,
//! and checks and timings of `bmux_raster::png` against it.
//!
//! ```sh
//! cargo run --offline --bin png -- synth ../../packages/raster/src/png/fixtures
//! cargo run --offline --bin png -- freeze ../../packages/raster/src/png/fixtures
//! cargo run --offline --release --bin png -- encode-check FILE...
//! cargo run --offline --release --bin png -- bench FILE...
//! ```
//!
//! `synth` writes hand-built PNGs (chunk-level edge cases) next to PngSuite and the
//! encoder-made fixtures. `freeze` records, for every fixture and `MUTATIONS` deterministic
//! corruptions of it, what each bmux decode path produced: RGBA (`bmux_raster::decode`),
//! native samples, dimensions under several metadata budgets, and the compositor's
//! metadata-skipping decode.

use std::fmt::Write as _;
use std::io::{Cursor, Write as _};
use std::path::Path;
use std::time::Instant;

use codec_reference::{digest, mutate};
use png::{BitDepth, ColorType, Decoder, Limits, Reader, Transformations};

const DIGEST: usize = 16;
const MUTATIONS: u64 = 24;
const BUDGETS: [u64; 6] = [0, 100, 300, 1000, 5000, 1 << 20];

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("synth") => synth(Path::new(&args[2])),
        Some("freeze") => freeze(Path::new(&args[2])),
        Some("encode-check") => encode_check(&args[2..]),
        Some("bench") => bench(&args[2..]),
        Some("profile") => profile(&args[2], &args[3], args[4].parse().unwrap()),
        _ => panic!(
            "usage: png synth DIR | freeze DIR | encode-check FILE... | bench FILE... | profile FILE decode|fast|balanced|reference-fast|reference-balanced SECONDS"
        ),
    }
}

// ------------------------------------------------------------ the retired bmux code

fn open(bytes: &[u8], max_w: u32, max_h: u32, alloc: u64) -> Result<Reader<Cursor<&[u8]>>, String> {
    let mut decoder = Decoder::new_with_limits(
        Cursor::new(bytes),
        Limits {
            bytes: usize::try_from(alloc).unwrap_or(usize::MAX),
        },
    );
    decoder.set_ignore_text_chunk(false);
    let header = decoder.read_header_info().map_err(|e| e.to_string())?;
    if header.width > max_w || header.height > max_h {
        return Err("PNG dimensions exceed limit".to_owned());
    }
    decoder.set_transformations(Transformations::EXPAND);
    decoder.read_info().map_err(|e| e.to_string())
}

fn read_frame(
    mut reader: Reader<Cursor<&[u8]>>,
    alloc: u64,
    min_capacity: usize,
) -> Result<Vec<u8>, String> {
    let len = reader
        .output_buffer_size()
        .ok_or("PNG buffer length overflow")?;
    let capacity = min_capacity.max(len);
    if capacity as u64 > alloc {
        return Err("PNG buffer exceeds allocation limit".to_owned());
    }
    let mut samples = vec![0; len];
    reader.next_frame(&mut samples).map_err(|e| e.to_string())?;
    Ok(samples)
}

fn layout(color: ColorType, depth: BitDepth) -> String {
    format!("{color:?}/{}", depth as u8)
}

/// `bmux_raster::decode` for PNG.
fn decode_rgba(bytes: &[u8], alloc: u64) -> Result<(u32, u32, Vec<u8>), String> {
    let reader = open(bytes, u32::MAX, u32::MAX, alloc)?;
    let (width, height) = reader.info().size();
    let (color, depth) = reader.output_color_type();
    let channels = color.samples();
    let len = (u64::from(width) * u64::from(height) * 4) as usize;
    let mut rgba = read_frame(reader, alloc, len)?;
    if depth == BitDepth::Sixteen {
        let n = rgba.len() / 2;
        for i in 0..n {
            let value = u16::from_be_bytes([rgba[2 * i], rgba[2 * i + 1]]);
            rgba[i] = ((u32::from(value) + 128) / 257) as u8;
        }
        rgba.truncate(n);
    }
    if color != ColorType::Rgba {
        rgba.resize(len, 0);
        for i in (0..len / 4).rev() {
            let p = i * channels;
            let gray = rgba[p];
            let pixel = match color {
                ColorType::Grayscale => [gray, gray, gray, 255],
                ColorType::GrayscaleAlpha => [gray, gray, gray, rgba[p + 1]],
                ColorType::Rgb => [rgba[p], rgba[p + 1], rgba[p + 2], 255],
                _ => return Err("unsupported".into()),
            };
            rgba[4 * i..4 * i + 4].copy_from_slice(&pixel);
        }
    }
    Ok((width, height, rgba))
}

/// The compositor's decode: no text or color profile, 4096-pixel edges, rows to RGBA.
fn decode_compositor(data: &[u8], max_bytes: usize) -> Result<(u32, u32, Vec<u8>), String> {
    if data.len() > max_bytes {
        return Err("input exceeds budget".into());
    }
    let mut decoder = Decoder::new_with_limits(Cursor::new(data), Limits { bytes: max_bytes });
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(Transformations::EXPAND);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let (width, height) = (reader.info().width, reader.info().height);
    let (color, depth) = reader.output_color_type();
    let channels = color.samples();
    let sample_bytes = if depth == BitDepth::Sixteen { 2 } else { 1 };
    let stride = width as usize * channels * sample_bytes;
    let length = stride.checked_mul(height as usize).ok_or("overflow")?;
    if width > 4096
        || height > 4096
        || length > max_bytes
        || u64::from(width) * u64::from(height) * 4 > max_bytes as u64
    {
        return Err("dimensions exceed budget".into());
    }
    let mut decoded = vec![0; length];
    let mut line = 0;
    while let Some(row) = reader.next_interlaced_row().map_err(|e| e.to_string())? {
        match row.interlace() {
            png::InterlaceInfo::Null(_) => {
                decoded[line * stride..(line + 1) * stride].copy_from_slice(row.data());
                line += 1;
            }
            png::InterlaceInfo::Adam7(info) => {
                png::expand_interlaced_row(
                    &mut decoded,
                    stride,
                    row.data(),
                    info,
                    (channels * sample_bytes * 8) as u8,
                );
            }
        }
    }
    Ok((width, height, decoded))
}

fn outcome<T>(
    result: std::thread::Result<Result<T, String>>,
    show: impl Fn(T) -> String,
) -> String {
    match result {
        Ok(Ok(value)) => show(value),
        Ok(Err(_)) => "error".to_owned(),
        Err(_) => "panic".to_owned(),
    }
}

/// Everything recorded for one input, tab-separated.
fn record(bytes: &[u8]) -> String {
    let catch = |f: &dyn Fn() -> String| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
            .unwrap_or_else(|_| "panic".to_owned())
    };
    let pixels =
        |(w, h, data): (u32, u32, Vec<u8>)| format!("{w}x{h}:{}", &digest(&data)[..DIGEST]);
    let rgba = catch(&|| outcome(Ok(decode_rgba(bytes, 1 << 26)), pixels));
    let native = catch(&|| {
        outcome(
            Ok(open(bytes, u32::MAX, u32::MAX, 1 << 26).and_then(|reader| {
                let (color, depth) = reader.output_color_type();
                read_frame(reader, 1 << 26, 0).map(|s| (layout(color, depth), s))
            })),
            |(layout, s)| format!("{layout}:{}", &digest(&s)[..DIGEST]),
        )
    });
    let budgets: Vec<String> = BUDGETS
        .iter()
        .map(|&budget| {
            catch(&|| {
                outcome(
                    Ok(open(bytes, u32::MAX, u32::MAX, budget).map(|r| r.info().size())),
                    |(w, h)| format!("{w}x{h}"),
                )
            })
        })
        .collect();
    let compositor = catch(&|| outcome(Ok(decode_compositor(bytes, 1 << 26)), pixels));
    format!("{rgba}\t{native}\t{}\t{compositor}", budgets.join(","))
}

/// PNG files in `dir` and one level of subdirectories, as relative paths.
fn fixtures(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if entry.file_type().unwrap().is_dir() {
            for inner in std::fs::read_dir(entry.path()).unwrap() {
                let inner = inner.unwrap().file_name().into_string().unwrap();
                if inner.ends_with(".png") {
                    names.push(format!("{name}/{inner}"));
                }
            }
        } else if name.ends_with(".png") {
            names.push(name);
        }
    }
    names.sort();
    names
}

fn freeze(dir: &Path) {
    std::panic::set_hook(Box::new(|_| {}));
    let mut expected = String::new();
    let mut mutations = String::new();
    for name in fixtures(dir) {
        let bytes = std::fs::read(dir.join(&name)).unwrap();
        writeln!(expected, "{name}\t{}", record(&bytes)).unwrap();
        for index in 0..MUTATIONS {
            writeln!(
                mutations,
                "{name}\t{index}\t{}",
                record(&mutate(&bytes, index))
            )
            .unwrap();
        }
    }
    std::fs::write(dir.join("expected.tsv"), expected).unwrap();
    std::fs::write(dir.join("mutations.tsv"), mutations).unwrap();
}

// ------------------------------------------------------------ hand-built fixtures

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut crc = flate2::Crc::new();
    crc.update(kind);
    crc.update(data);
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(data).unwrap();
    z.finish().unwrap()
}

fn ihdr(w: u32, h: u32, depth: u8, color: u8, interlace: u8) -> Vec<u8> {
    let mut d = w.to_be_bytes().to_vec();
    d.extend_from_slice(&h.to_be_bytes());
    d.extend_from_slice(&[depth, color, 0, 0, interlace]);
    d
}

/// A PNG of the given header, chunks before the image data, IDAT pieces and trailer chunks.
fn build(
    header: Vec<u8>,
    before: &[(&[u8; 4], Vec<u8>)],
    idat: &[Vec<u8>],
    after: &[(&[u8; 4], Vec<u8>)],
) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &header);
    for (kind, data) in before {
        chunk(&mut out, kind, data);
    }
    for piece in idat {
        chunk(&mut out, b"IDAT", piece);
    }
    for (kind, data) in after {
        chunk(&mut out, kind, data);
    }
    out
}

fn synth(dir: &Path) {
    let rows8 = |w: usize, h: usize, bpp: usize, filter: u8| -> Vec<u8> {
        (0..h)
            .flat_map(|y| {
                std::iter::once(filter).chain((0..w * bpp).map(move |x| (x * 7 + y * 13) as u8))
            })
            .collect()
    };
    let rgb = rows8(9, 7, 3, 0);
    let image = zlib(&rgb);
    let iend = || (b"IEND", Vec::new());
    let profile = {
        let mut d = b"icc\0\0".to_vec();
        d.extend_from_slice(&zlib(&[7; 3000]));
        d
    };
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "split-idat",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[],
                &image.chunks(5).map(<[u8]>::to_vec).collect::<Vec<_>>(),
                &[iend()],
            ),
        ),
        (
            "empty-idat-pieces",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[],
                &[vec![], image.clone(), vec![]],
                &[iend()],
            ),
        ),
        (
            "no-iend",
            build(ihdr(9, 7, 8, 2, 0), &[], &[image.clone()], &[]),
        ),
        (
            "trailing-chunk-no-iend",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[],
                &[image.clone()],
                &[(b"tEXt", b"a\0b".to_vec())],
            ),
        ),
        (
            "text-chunks",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[
                    (b"tEXt", b"Title\0hello".to_vec()),
                    (b"zTXt", b"k\0\0x".to_vec()),
                    (b"iTXt", b"k\0\0\0\0\0v".to_vec()),
                ],
                &[image.clone()],
                &[iend()],
            ),
        ),
        (
            "big-text",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[(b"tEXt", {
                    let mut t = b"Comment\0".to_vec();
                    t.extend(std::iter::repeat_n(b'x', 3000));
                    t
                })],
                &[image.clone()],
                &[iend()],
            ),
        ),
        (
            "bad-text-keyword",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[(b"tEXt", b"\0x".to_vec())],
                &[image.clone()],
                &[iend()],
            ),
        ),
        (
            "iccp",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[(b"iCCP", profile.clone())],
                &[image.clone()],
                &[iend()],
            ),
        ),
        (
            "iccp-corrupt",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[(b"iCCP", b"icc\0\0garbage".to_vec())],
                &[image.clone()],
                &[iend()],
            ),
        ),
        (
            "iccp-twice",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[(b"iCCP", profile.clone()), (b"iCCP", profile)],
                &[image.clone()],
                &[iend()],
            ),
        ),
        (
            "exif",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[(b"eXIf", vec![1; 700])],
                &[image.clone()],
                &[iend()],
            ),
        ),
        (
            "unknown-ancillary",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[(b"zzZz", vec![1; 10])],
                &[image.clone()],
                &[iend()],
            ),
        ),
        (
            "unknown-critical",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[(b"ZZZZ", vec![1; 10])],
                &[image.clone()],
                &[iend()],
            ),
        ),
        (
            "garbage-after-zlib",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[],
                &[{
                    let mut d = image.clone();
                    d.extend_from_slice(b"garbage!");
                    d
                }],
                &[iend()],
            ),
        ),
        (
            "bad-adler",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[],
                &[{
                    let mut d = image.clone();
                    let n = d.len();
                    d[n - 1] ^= 0xff;
                    d
                }],
                &[iend()],
            ),
        ),
        (
            "short-data",
            build(ihdr(9, 8, 8, 2, 0), &[], &[image.clone()], &[iend()]),
        ),
        (
            "bad-filter",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[],
                &[zlib(&rows8(9, 7, 3, 5))],
                &[iend()],
            ),
        ),
        (
            "paeth-rows",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[],
                &[zlib(&rows8(9, 7, 3, 4))],
                &[iend()],
            ),
        ),
        (
            "idat-after-chunk",
            build(
                ihdr(9, 7, 8, 2, 0),
                &[],
                &[image[..10].to_vec()],
                &[
                    (b"tEXt", b"a\0b".to_vec()),
                    (b"IDAT", image[10..].to_vec()),
                    iend(),
                ],
            ),
        ),
        (
            "plte-not-triples",
            build(
                ihdr(2, 1, 8, 3, 0),
                &[(b"PLTE", vec![1, 2, 3, 4])],
                &[zlib(&[0, 0, 1])],
                &[iend()],
            ),
        ),
        (
            "plte-twice",
            build(
                ihdr(2, 1, 8, 3, 0),
                &[(b"PLTE", vec![1, 2, 3]), (b"PLTE", vec![4, 5, 6])],
                &[zlib(&[0, 0, 0])],
                &[iend()],
            ),
        ),
        (
            "no-plte",
            build(ihdr(2, 1, 8, 3, 0), &[], &[zlib(&[0, 0, 0])], &[iend()]),
        ),
        (
            "index-past-palette",
            build(
                ihdr(3, 1, 8, 3, 0),
                &[(b"PLTE", vec![1, 2, 3, 4, 5, 6])],
                &[zlib(&[0, 0, 1, 200])],
                &[iend()],
            ),
        ),
        (
            "trns-longer-than-palette",
            build(
                ihdr(2, 1, 8, 3, 0),
                &[(b"PLTE", vec![1, 2, 3]), (b"tRNS", vec![5, 6])],
                &[zlib(&[0, 0, 1])],
                &[iend()],
            ),
        ),
        (
            "trns-before-plte",
            build(
                ihdr(2, 1, 8, 3, 0),
                &[(b"tRNS", vec![5]), (b"PLTE", vec![1, 2, 3, 4, 5, 6])],
                &[zlib(&[0, 0, 1])],
                &[iend()],
            ),
        ),
        (
            "trns-gray-short",
            build(
                ihdr(2, 1, 8, 0, 0),
                &[(b"tRNS", vec![0])],
                &[zlib(&[0, 0, 1])],
                &[iend()],
            ),
        ),
        (
            "trns-gray4",
            build(
                ihdr(4, 1, 4, 0, 0),
                &[(b"tRNS", vec![0, 3])],
                &[zlib(&[0, 0x13, 0x3f])],
                &[iend()],
            ),
        ),
        (
            "trns-gray16",
            build(
                ihdr(2, 1, 16, 0, 0),
                &[(b"tRNS", vec![1, 2])],
                &[zlib(&[0, 1, 2, 1, 3])],
                &[iend()],
            ),
        ),
        (
            "trns-rgb8",
            build(
                ihdr(2, 1, 8, 2, 0),
                &[(b"tRNS", vec![0, 1, 0, 2, 0, 3])],
                &[zlib(&[0, 1, 2, 3, 1, 2, 4])],
                &[iend()],
            ),
        ),
        (
            "trns-rgba",
            build(
                ihdr(1, 1, 8, 6, 0),
                &[(b"tRNS", vec![0, 1, 0, 2, 0, 3])],
                &[zlib(&[0, 1, 2, 3, 4])],
                &[iend()],
            ),
        ),
        (
            "trns-twice",
            build(
                ihdr(2, 1, 8, 0, 0),
                &[(b"tRNS", vec![0, 1]), (b"tRNS", vec![0, 2])],
                &[zlib(&[0, 1, 2])],
                &[iend()],
            ),
        ),
        (
            "ihdr-twice",
            build(
                ihdr(2, 1, 8, 0, 0),
                &[(b"IHDR", ihdr(2, 1, 8, 0, 0))],
                &[zlib(&[0, 1, 2])],
                &[iend()],
            ),
        ),
        (
            "iend-first",
            build(
                ihdr(2, 1, 8, 0, 0),
                &[(b"IEND", vec![])],
                &[zlib(&[0, 1, 2])],
                &[iend()],
            ),
        ),
        (
            "interlaced-1x1",
            build(ihdr(1, 1, 8, 2, 1), &[], &[zlib(&[0, 9, 8, 7])], &[iend()]),
        ),
        (
            "interlaced-3x5-gray2",
            build(
                ihdr(3, 5, 2, 0, 1),
                &[],
                &[zlib(&[
                    0, 0x40, 0, 0x80, 0, 0xc0, 0, 0x50, 0, 0x60, 0, 0x70, 0, 0x90,
                ])],
                &[iend()],
            ),
        ),
        (
            "fctl-default",
            build(
                ihdr(2, 1, 8, 0, 0),
                &[
                    (b"acTL", [1u32.to_be_bytes(), 0u32.to_be_bytes()].concat()),
                    (b"fcTL", fctl(0, 2, 1, 0, 0)),
                ],
                &[zlib(&[0, 1, 2])],
                &[iend()],
            ),
        ),
        (
            "fctl-smaller",
            build(
                ihdr(2, 1, 8, 0, 0),
                &[(b"fcTL", fctl(0, 1, 1, 0, 0))],
                &[zlib(&[0, 1, 2])],
                &[iend()],
            ),
        ),
        (
            "fctl-sequence",
            build(
                ihdr(2, 1, 8, 0, 0),
                &[(b"fcTL", fctl(1, 2, 1, 0, 0))],
                &[zlib(&[0, 1, 2])],
                &[iend()],
            ),
        ),
        (
            "fdat-first",
            build(
                ihdr(2, 1, 8, 0, 0),
                &[(b"fdAT", vec![0, 0, 0, 0, 1])],
                &[zlib(&[0, 1, 2])],
                &[iend()],
            ),
        ),
        (
            "huge-dimensions",
            build(
                ihdr(0x7fff_ffff, 0x7fff_ffff, 16, 6, 0),
                &[],
                &[zlib(&[0])],
                &[iend()],
            ),
        ),
        (
            "plte-for-rgb",
            build(
                ihdr(2, 1, 8, 2, 0),
                &[(b"PLTE", vec![1, 2, 3])],
                &[zlib(&[0, 1, 2, 3, 4, 5, 6])],
                &[iend()],
            ),
        ),
        ("bad-ancillary-crc", {
            let mut b = build(
                ihdr(2, 1, 8, 0, 0),
                &[(b"gAMA", vec![0, 0, 177, 143])],
                &[zlib(&[0, 1, 2])],
                &[iend()],
            );
            b[33 + 12] ^= 1;
            b
        }),
        ("bad-idat-crc", {
            let mut b = build(ihdr(2, 1, 8, 0, 0), &[], &[zlib(&[0, 1, 2])], &[iend()]);
            let n = b.len();
            b[n - 13] ^= 1;
            b
        }),
    ];
    for (name, bytes) in cases {
        std::fs::write(dir.join(format!("synth-{name}.png")), bytes).unwrap();
    }
}

fn fctl(sequence: u32, w: u32, h: u32, x: u32, y: u32) -> Vec<u8> {
    let mut d = Vec::new();
    for v in [sequence, w, h, x, y] {
        d.extend_from_slice(&v.to_be_bytes());
    }
    d.extend_from_slice(&[0, 1, 0, 10, 0, 0]);
    d
}

// ------------------------------------------------------------ encoding and timing

fn reference_encode(
    width: u32,
    height: u32,
    color: ColorType,
    data: &[u8],
    compression: png::Compression,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(color);
    encoder.set_depth(BitDepth::Eight);
    encoder.set_compression(compression);
    encoder.set_filter(png::Filter::Adaptive);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(data).unwrap();
    writer.finish().unwrap();
    out
}

fn rgba_of(path: &str) -> (u32, u32, Vec<u8>) {
    let bytes = std::fs::read(path).unwrap();
    if bytes.starts_with(b"\x89PNG") {
        return decode_rgba(&bytes, 1 << 30).unwrap();
    }
    // Photos come as JPEG: decode them (opaque RGBA) to measure PNG encoding of the pixels.
    let raster = bmux_raster::decode(&bytes, u32::MAX, u32::MAX, 1 << 30).unwrap();
    (raster.width, raster.height, raster.rgba)
}

/// Our encodings must decode to the same pixels in png 0.18.1; report sizes against its.
fn encode_check(paths: &[String]) {
    println!(
        "{:<40} {:>10} {:>10} {:>8} {:>10} {:>10} {:>8}",
        "image", "fast ref", "fast ours", "ratio", "bal ref", "bal ours", "ratio"
    );
    for path in paths {
        let (w, h, rgba) = rgba_of(path);
        let layout = bmux_raster::png::Layout {
            color: bmux_raster::png::ColorType::Rgba,
            sixteen_bit: false,
        };
        let mut line = format!(
            "{:<40}",
            Path::new(path).file_name().unwrap().to_string_lossy()
        );
        for (theirs, ours) in [
            (png::Compression::Fast, bmux_raster::png::Compression::Fast),
            (
                png::Compression::Balanced,
                bmux_raster::png::Compression::Balanced,
            ),
        ] {
            let reference = reference_encode(w, h, ColorType::Rgba, &rgba, theirs);
            let mine = bmux_raster::png::encode(w, h, layout, &rgba, ours).unwrap();
            assert_eq!(
                decode_rgba(&mine, 1 << 30).unwrap().2,
                rgba,
                "{path}: our PNG decodes differently in png 0.18.1"
            );
            write!(
                line,
                " {:>10} {:>10} {:>7.3}x",
                reference.len(),
                mine.len(),
                mine.len() as f64 / reference.len() as f64
            )
            .unwrap();
        }
        println!("{line}");
    }
}

/// Time `reference` and `ours` in alternating trials; print best and median of each.
fn compare<A, B>(label: &str, mut reference: impl FnMut() -> A, mut ours: impl FnMut() -> B) {
    let trials = std::env::var("PNG_TRIALS")
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or(15);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    std::hint::black_box(reference());
    std::hint::black_box(ours());
    for _ in 0..trials {
        let start = Instant::now();
        std::hint::black_box(reference());
        a.push(start.elapsed().as_secs_f64() * 1e3);
        let start = Instant::now();
        std::hint::black_box(ours());
        b.push(start.elapsed().as_secs_f64() * 1e3);
    }
    a.sort_by(f64::total_cmp);
    b.sort_by(f64::total_cmp);
    let (ab, am, bb, bm) = (a[0], a[a.len() / 2], b[0], b[b.len() / 2]);
    println!(
        "  {label:<16} png best {ab:9.3} med {am:9.3} | ours best {bb:9.3} med {bm:9.3} ms | ratio best {:.3} med {:.3}",
        bb / ab,
        bm / am
    );
}

fn bench(paths: &[String]) {
    let only = std::env::var("PNG_BENCH").unwrap_or_default();
    let wanted = |mode: &str| only.is_empty() || only == mode;
    for path in paths {
        let bytes = std::fs::read(path).unwrap();
        let (w, h, rgba) = rgba_of(path);
        println!(
            "== {} ({w}x{h}, {} bytes)",
            Path::new(path).file_name().unwrap().to_string_lossy(),
            bytes.len()
        );
        if wanted("decode") {
            compare(
                "decode",
                || decode_rgba(&bytes, 1 << 30).unwrap(),
                || bmux_raster::decode(&bytes, u32::MAX, u32::MAX, 1 << 30).unwrap(),
            );
        }
        let layout = bmux_raster::png::Layout {
            color: bmux_raster::png::ColorType::Rgba,
            sixteen_bit: false,
        };
        for (label, theirs, ours) in [
            (
                "encode fast",
                png::Compression::Fast,
                bmux_raster::png::Compression::Fast,
            ),
            (
                "encode balanced",
                png::Compression::Balanced,
                bmux_raster::png::Compression::Balanced,
            ),
        ] {
            if !wanted(label.trim_start_matches("encode ")) {
                continue;
            }
            compare(
                label,
                || reference_encode(w, h, ColorType::Rgba, &rgba, theirs),
                || bmux_raster::png::encode(w, h, layout, &rgba, ours).unwrap(),
            );
        }
    }
}

/// Repeat one operation for a profiler to sample.
fn profile(path: &str, mode: &str, seconds: f64) {
    let bytes = std::fs::read(path).unwrap();
    let (w, h, rgba) = rgba_of(path);
    let layout = bmux_raster::png::Layout {
        color: bmux_raster::png::ColorType::Rgba,
        sixteen_bit: false,
    };
    let start = Instant::now();
    let mut n = 0_usize;
    while start.elapsed().as_secs_f64() < seconds {
        n += match mode {
            "decode" => bmux_raster::decode(&bytes, u32::MAX, u32::MAX, 1 << 30)
                .unwrap()
                .rgba
                .len(),
            "reference-fast" => {
                reference_encode(w, h, ColorType::Rgba, &rgba, png::Compression::Fast).len()
            }
            "reference-balanced" => {
                reference_encode(w, h, ColorType::Rgba, &rgba, png::Compression::Balanced).len()
            }
            "fast" => {
                bmux_raster::png::encode(w, h, layout, &rgba, bmux_raster::png::Compression::Fast)
                    .unwrap()
                    .len()
            }
            _ => bmux_raster::png::encode(
                w,
                h,
                layout,
                &rgba,
                bmux_raster::png::Compression::Balanced,
            )
            .unwrap()
            .len(),
        };
    }
    println!("{n}");
}
