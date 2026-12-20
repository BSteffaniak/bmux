//! WOFF 2.0 decoding: the table directory, collection directories, and the `glyf` /
//! `loca` and `hmtx` transforms, reassembled into SFNT.
//!
//! The compressed stream is Brotli. [`decode`] and [`decode_face`] decompress it with
//! `switchy_brotli`; [`decode_with`] takes any `decompress(input, expected_len)` callback.

use crate::reader::{Reader, Tag};
use crate::sfnt::{FontError, build_sfnt};

/// Decompress `input` into exactly `expected` bytes, or `None` on failure.
pub type Decompress<'a> = dyn Fn(&[u8], usize) -> Option<Vec<u8>> + 'a;

const KNOWN_TAGS: [&[u8; 4]; 63] = [
    b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm",
    b"glyf", b"loca", b"prep", b"CFF ", b"VORG", b"EBDT", b"EBLC", b"gasp", b"hdmx", b"kern",
    b"LTSH", b"PCLT", b"VDMX", b"vhea", b"vmtx", b"BASE", b"GDEF", b"GPOS", b"GSUB", b"EBSC",
    b"JSTF", b"MATH", b"CBDT", b"CBLC", b"COLR", b"CPAL", b"SVG ", b"sbix", b"acnt", b"avar",
    b"bdat", b"bloc", b"bsln", b"cvar", b"fdsc", b"feat", b"fmtx", b"fvar", b"gvar", b"hsty",
    b"just", b"lcar", b"mort", b"morx", b"opbd", b"prop", b"trak", b"Zapf", b"Silf", b"Glat",
    b"Gloc", b"Feat", b"Sill",
];

const MALFORMED: FontError = FontError::Malformed("WOFF2 data");

fn base128(r: &mut Reader<'_>) -> Result<u32, FontError> {
    let mut value = 0u32;
    for i in 0..5 {
        let b = r.u8().ok_or(MALFORMED)?;
        if i == 0 && b == 0x80 {
            return Err(FontError::Malformed("WOFF2 UIntBase128 has a leading zero"));
        }
        if value & 0xFE00_0000 != 0 {
            return Err(FontError::Malformed("WOFF2 UIntBase128 overflows"));
        }
        value = (value << 7) | u32::from(b & 0x7f);
        if b & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(FontError::Malformed("WOFF2 UIntBase128 is too long"))
}

fn u255(r: &mut Reader<'_>) -> Option<u16> {
    let code = r.u8()?;
    match code {
        253 => r.u16(),
        255 => Some(u16::from(r.u8()?) + 253),
        254 => Some(u16::from(r.u8()?) + 506),
        _ => Some(u16::from(code)),
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    tag: Tag,
    orig: usize,
    stored: usize,
    transform: bool,
}

/// Decode WOFF2 `data` (the first face of a collection) into SFNT bytes, refusing output
/// larger than `limit`.
///
/// # Errors
///
/// As [`decode_with`].
pub fn decode(data: &[u8], limit: usize) -> Result<Vec<u8>, FontError> {
    decode_face(data, 0, limit)
}

/// Decode face `index` of WOFF2 `data` into SFNT bytes with the built-in Brotli decoder
/// (`switchy_brotli`), refusing output larger than `limit`.
///
/// # Errors
///
/// As [`decode_with`].
pub fn decode_face(data: &[u8], index: u32, limit: usize) -> Result<Vec<u8>, FontError> {
    decode_with(data, index, limit, &brotli)
}

/// The table data stream decompresses to exactly `expected` bytes: anything more fails at
/// the limit, anything less fails the length check in [`finish`].
fn brotli(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    switchy_brotli::decompress(input, expected).ok()
}

/// Decode face `index` of WOFF2 `data` into SFNT bytes (a collection decodes to one face),
/// refusing output larger than `limit`.
///
/// # Errors
///
/// Returns [`FontError::UnknownFormat`] for non-WOFF2 data, [`FontError::Malformed`] for
/// inconsistent directories, decompression failures or bad transforms,
/// [`FontError::FaceIndexOutOfRange`] for a bad collection index, and
/// [`FontError::LimitExceeded`] when sizes exceed `limit`.
pub fn decode_with(
    data: &[u8],
    index: u32,
    limit: usize,
    decompress: &Decompress<'_>,
) -> Result<Vec<u8>, FontError> {
    let mut r = Reader::new(data);
    if r.tag() != Some(Tag::new(b"wOF2")) {
        return Err(FontError::UnknownFormat);
    }
    let flavor = r.u32().ok_or(MALFORMED)?;
    let _length = r.u32().ok_or(MALFORMED)?;
    let num_tables = r.u16().ok_or(MALFORMED)?;
    r.skip(2);
    let total_sfnt = r.u32().ok_or(MALFORMED)? as usize;
    let compressed_len = r.u32().ok_or(MALFORMED)? as usize;
    if total_sfnt > limit {
        return Err(FontError::LimitExceeded);
    }
    r.seek(48);
    let mut entries = Vec::with_capacity(usize::from(num_tables));
    for _ in 0..num_tables {
        let flags = r.u8().ok_or(MALFORMED)?;
        let tag = if flags & 0x3f == 63 {
            r.tag().ok_or(MALFORMED)?
        } else {
            Tag::new(KNOWN_TAGS[usize::from(flags & 0x3f)])
        };
        let version = flags >> 6;
        let orig = base128(&mut r)? as usize;
        let is_glyf_loca = tag == Tag::new(b"glyf") || tag == Tag::new(b"loca");
        let transform = if is_glyf_loca {
            version == 0
        } else {
            version != 0
        };
        if version != 0 && !is_glyf_loca && tag != Tag::new(b"hmtx") {
            return Err(FontError::Malformed(
                "WOFF2 transform on a table without one",
            ));
        }
        let stored = if transform {
            base128(&mut r)? as usize
        } else {
            orig
        };
        if tag == Tag::new(b"loca") && transform && stored != 0 {
            return Err(FontError::Malformed("WOFF2 transformed loca must be empty"));
        }
        entries.push(Entry {
            tag,
            orig,
            stored,
            transform,
        });
    }
    // Collections list which tables belong to each face.
    let (face_tables, face_flavor) = if flavor == u32::from_be_bytes(*b"ttcf") {
        let _version = r.u32().ok_or(MALFORMED)?;
        let fonts = u255(&mut r).ok_or(MALFORMED)?;
        let mut chosen = None;
        let mut face_flavor = 0;
        for f in 0..u32::from(fonts) {
            let n = u255(&mut r).ok_or(MALFORMED)?;
            let fl = r.u32().ok_or(MALFORMED)?;
            let mut indices = Vec::with_capacity(usize::from(n));
            for _ in 0..n {
                let i = usize::from(u255(&mut r).ok_or(MALFORMED)?);
                if i >= entries.len() {
                    return Err(FontError::Malformed("WOFF2 collection table index"));
                }
                indices.push(i);
            }
            if f == index {
                chosen = Some(indices);
                face_flavor = fl;
            }
        }
        (chosen.ok_or(FontError::FaceIndexOutOfRange)?, face_flavor)
    } else {
        if index != 0 {
            return Err(FontError::FaceIndexOutOfRange);
        }
        ((0..entries.len()).collect(), flavor)
    };
    finish(
        data,
        r.pos(),
        compressed_len,
        &entries,
        &face_tables,
        face_flavor,
        limit,
        decompress,
    )
}

#[allow(clippy::too_many_arguments)] // Internal continuation of decode_with.
fn finish(
    data: &[u8],
    stream_at: usize,
    compressed_len: usize,
    entries: &[Entry],
    chosen: &[usize],
    flavor: u32,
    limit: usize,
    decompress: &Decompress<'_>,
) -> Result<Vec<u8>, FontError> {
    let total: usize = entries
        .iter()
        .map(|e| e.stored)
        .try_fold(0usize, usize::checked_add)
        .ok_or(MALFORMED)?;
    if total > limit {
        return Err(FontError::LimitExceeded);
    }
    let compressed = crate::reader::slice(data, stream_at, compressed_len)
        .ok_or(FontError::Malformed("WOFF2 stream out of range"))?;
    let stream = decompress(compressed, total)
        .ok_or(FontError::Malformed("WOFF2 stream does not decompress"))?;
    if stream.len() != total {
        return Err(FontError::Malformed("WOFF2 stream has the wrong length"));
    }
    let mut offsets = Vec::with_capacity(entries.len());
    let mut at = 0usize;
    for e in entries {
        offsets.push(at);
        at += e.stored;
    }
    let table = |i: usize| &stream[offsets[i]..offsets[i] + entries[i].stored];
    let find = |tag: &[u8; 4]| {
        chosen
            .iter()
            .copied()
            .find(|&i| entries[i].tag == Tag::new(tag))
    };
    let mut out: Vec<(Tag, Vec<u8>)> = Vec::with_capacity(chosen.len());
    let glyf_result = match find(b"glyf") {
        Some(g) if entries[g].transform => Some(reconstruct_glyf(table(g), limit)?),
        _ => None,
    };
    for &i in chosen {
        let e = entries[i];
        let bytes = if e.tag == Tag::new(b"glyf") && e.transform {
            glyf_result.as_ref().map(|r| r.0.clone()).ok_or(MALFORMED)?
        } else if e.tag == Tag::new(b"loca") && e.transform {
            let loca = glyf_result.as_ref().map(|r| r.1.clone()).ok_or(MALFORMED)?;
            if loca.len() != e.orig {
                return Err(FontError::Malformed("WOFF2 loca length mismatch"));
            }
            loca
        } else if e.tag == Tag::new(b"hmtx") && e.transform {
            let hhea = find(b"hhea").map(table).ok_or(MALFORMED)?;
            let maxp = find(b"maxp").map(table).ok_or(MALFORMED)?;
            let x_mins = glyf_result
                .as_ref()
                .map(|r| r.2.as_slice())
                .ok_or(MALFORMED)?;
            reconstruct_hmtx(table(i), hhea, maxp, x_mins)?
        } else {
            table(i).to_vec()
        };
        out.push((e.tag, bytes));
    }
    Ok(build_sfnt(flavor, &out))
}

const fn with_sign(flag: u8, base: i32) -> i32 {
    if flag & 1 != 0 { base } else { -base }
}

/// Rebuilt glyf, loca and per-glyph x minimum.
type Rebuilt = (Vec<u8>, Vec<u8>, Vec<i16>);

/// Rebuild `glyf` and `loca` from the transformed `glyf` table.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)] // WOFF2 section 5 glyf reconstruction.
fn reconstruct_glyf(data: &[u8], limit: usize) -> Result<Rebuilt, FontError> {
    let mut h = Reader::new(data);
    let bad = FontError::Malformed("WOFF2 glyf transform");
    h.skip(2);
    let options = h.u16().ok_or(bad)?;
    let num_glyphs = usize::from(h.u16().ok_or(bad)?);
    let index_format = h.u16().ok_or(bad)?;
    let mut sizes = [0usize; 7];
    for s in &mut sizes {
        *s = h.u32().ok_or(bad)? as usize;
    }
    let mut at = h.pos();
    let mut stream = |len: usize| -> Result<&[u8], FontError> {
        let s = crate::reader::slice(data, at, len).ok_or(bad)?;
        at += len;
        Ok(s)
    };
    let contours = stream(sizes[0])?;
    let points = stream(sizes[1])?;
    let flags = stream(sizes[2])?;
    let glyphs = stream(sizes[3])?;
    let composites = stream(sizes[4])?;
    let bboxes = stream(sizes[5])?;
    let instructions = stream(sizes[6])?;
    let overlap = if options & 1 != 0 {
        Some(stream(num_glyphs.div_ceil(8))?)
    } else {
        None
    };
    let bitmap_len = 4 * num_glyphs.div_ceil(32);
    let bbox_bitmap = bboxes.get(..bitmap_len).ok_or(bad)?;
    let mut bbox_r = Reader::new(bboxes);
    bbox_r.skip(bitmap_len);
    let (mut c_r, mut p_r, mut f_r, mut g_r, mut comp_r, mut i_r) = (
        Reader::new(contours),
        Reader::new(points),
        Reader::new(flags),
        Reader::new(glyphs),
        Reader::new(composites),
        Reader::new(instructions),
    );
    let mut glyf = Vec::new();
    let mut offsets = Vec::with_capacity(num_glyphs + 1);
    let mut x_mins = Vec::with_capacity(num_glyphs);
    for g in 0..num_glyphs {
        offsets.push(glyf.len());
        let n_contours = c_r.i16().ok_or(bad)?;
        let has_bbox = bbox_bitmap[g >> 3] & (0x80 >> (g & 7)) != 0;
        let explicit_bbox = if has_bbox {
            Some([
                bbox_r.i16().ok_or(bad)?,
                bbox_r.i16().ok_or(bad)?,
                bbox_r.i16().ok_or(bad)?,
                bbox_r.i16().ok_or(bad)?,
            ])
        } else {
            None
        };
        if n_contours == 0 {
            if has_bbox {
                return Err(FontError::Malformed("WOFF2 empty glyph with a bbox"));
            }
            x_mins.push(0);
            continue;
        }
        if n_contours < 0 {
            // Composite: copy component records, then optional instructions.
            let start = comp_r.pos();
            let mut more = true;
            let mut have_instructions = false;
            while more {
                let flag = comp_r.u16().ok_or(bad)?;
                comp_r.skip(2);
                comp_r.skip(if flag & 1 != 0 { 4 } else { 2 });
                comp_r.skip(if flag & 0x8 != 0 {
                    2
                } else if flag & 0x40 != 0 {
                    4
                } else if flag & 0x80 != 0 {
                    8
                } else {
                    0
                });
                have_instructions |= flag & 0x100 != 0;
                more = flag & 0x20 != 0;
            }
            let records = composites.get(start..comp_r.pos()).ok_or(bad)?;
            let bbox =
                explicit_bbox.ok_or(FontError::Malformed("WOFF2 composite without a bbox"))?;
            glyf.extend_from_slice(&(-1i16).to_be_bytes());
            for v in bbox {
                glyf.extend_from_slice(&v.to_be_bytes());
            }
            glyf.extend_from_slice(records);
            if have_instructions {
                let len = u255(&mut g_r).ok_or(bad)?;
                glyf.extend_from_slice(&len.to_be_bytes());
                glyf.extend_from_slice(i_r.bytes(usize::from(len)).ok_or(bad)?);
            }
            x_mins.push(bbox[0]);
            glyf.resize(glyf.len().next_multiple_of(4), 0);
            continue;
        }
        let n_contours = usize::from(n_contours.cast_unsigned());
        let mut ends = Vec::with_capacity(n_contours);
        let mut total = 0usize;
        for _ in 0..n_contours {
            total += usize::from(u255(&mut p_r).ok_or(bad)?);
            if total == 0 || total > 65_536 {
                return Err(bad);
            }
            ends.push(total - 1);
        }
        let mut pts: Vec<(i32, i32, bool)> = Vec::with_capacity(total);
        let (mut x, mut y) = (0i32, 0i32);
        for _ in 0..total {
            let flag = f_r.u8().ok_or(bad)?;
            let on = flag & 0x80 == 0;
            let f = flag & 0x7f;
            let n = if f < 84 {
                1
            } else if f < 120 {
                2
            } else if f < 124 {
                3
            } else {
                4
            };
            let b = g_r.bytes(n).ok_or(bad)?;
            let b0 = i32::from(b[0]);
            let (dx, dy) = if f < 10 {
                (0, with_sign(f, ((i32::from(f) & 0x0e) << 7) + b0))
            } else if f < 20 {
                (with_sign(f, (((i32::from(f) - 10) & 0x0e) << 7) + b0), 0)
            } else if f < 84 {
                let q = i32::from(f) - 20;
                (
                    with_sign(f, 1 + (q & 0x30) + (b0 >> 4)),
                    with_sign(f >> 1, 1 + ((q & 0x0c) << 2) + (b0 & 0x0f)),
                )
            } else if f < 120 {
                let q = i32::from(f) - 84;
                (
                    with_sign(f, 1 + ((q / 12) << 8) + b0),
                    with_sign(f >> 1, 1 + (((q % 12) >> 2) << 8) + i32::from(b[1])),
                )
            } else if f < 124 {
                let b1 = i32::from(b[1]);
                (
                    with_sign(f, (b0 << 4) + (b1 >> 4)),
                    with_sign(f >> 1, ((b1 & 0x0f) << 8) + i32::from(b[2])),
                )
            } else {
                (
                    with_sign(f, (b0 << 8) + i32::from(b[1])),
                    with_sign(f >> 1, (i32::from(b[2]) << 8) + i32::from(b[3])),
                )
            };
            x += dx;
            y += dy;
            pts.push((x, y, on));
        }
        let inst_len = u255(&mut g_r).ok_or(bad)?;
        let inst = i_r.bytes(usize::from(inst_len)).ok_or(bad)?;
        let bbox = explicit_bbox.unwrap_or_else(|| {
            let clamp =
                |v: i32| i16::try_from(v).unwrap_or(if v < 0 { i16::MIN } else { i16::MAX });
            let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
            for &(px, py, _) in &pts {
                x0 = x0.min(px);
                y0 = y0.min(py);
                x1 = x1.max(px);
                y1 = y1.max(py);
            }
            [clamp(x0), clamp(y0), clamp(x1), clamp(y1)]
        });
        x_mins.push(bbox[0]);
        glyf.extend_from_slice(&i16::try_from(n_contours).map_err(|_| bad)?.to_be_bytes());
        for v in bbox {
            glyf.extend_from_slice(&v.to_be_bytes());
        }
        for e in &ends {
            glyf.extend_from_slice(&u16::try_from(*e).map_err(|_| bad)?.to_be_bytes());
        }
        glyf.extend_from_slice(&inst_len.to_be_bytes());
        glyf.extend_from_slice(inst);
        let overlap_bit = overlap.is_some_and(|o| o[g >> 3] & (0x80 >> (g & 7)) != 0);
        // Flags (uncompressed) then coordinates in long or short form.
        let (mut px, mut py) = (0i32, 0i32);
        let mut xs = Vec::new();
        let mut ys = Vec::new();
        for (k, &(x, y, on)) in pts.iter().enumerate() {
            let (dx, dy) = (x - px, y - py);
            px = x;
            py = y;
            let mut flag = u8::from(on);
            if k == 0 && overlap_bit {
                flag |= 0x40;
            }
            if dx == 0 {
                flag |= 0x10;
            } else if dx.abs() < 256 {
                flag |= 0x02 | if dx > 0 { 0x10 } else { 0 };
                xs.push(u8::try_from(dx.abs()).map_err(|_| bad)?);
            } else {
                xs.extend_from_slice(&i16::try_from(dx).map_err(|_| bad)?.to_be_bytes());
            }
            if dy == 0 {
                flag |= 0x20;
            } else if dy.abs() < 256 {
                flag |= 0x04 | if dy > 0 { 0x20 } else { 0 };
                ys.push(u8::try_from(dy.abs()).map_err(|_| bad)?);
            } else {
                ys.extend_from_slice(&i16::try_from(dy).map_err(|_| bad)?.to_be_bytes());
            }
            glyf.push(flag);
        }
        glyf.extend_from_slice(&xs);
        glyf.extend_from_slice(&ys);
        glyf.resize(glyf.len().next_multiple_of(4), 0);
        if glyf.len() > limit {
            return Err(FontError::LimitExceeded);
        }
    }
    offsets.push(glyf.len());
    let long = index_format != 0;
    let mut loca = Vec::with_capacity((num_glyphs + 1) * if long { 4 } else { 2 });
    for o in offsets {
        if long {
            loca.extend_from_slice(&u32::try_from(o).map_err(|_| bad)?.to_be_bytes());
        } else {
            loca.extend_from_slice(&u16::try_from(o / 2).map_err(|_| bad)?.to_be_bytes());
        }
    }
    Ok((glyf, loca, x_mins))
}

fn reconstruct_hmtx(
    data: &[u8],
    hhea: &[u8],
    maxp: &[u8],
    x_mins: &[i16],
) -> Result<Vec<u8>, FontError> {
    let bad = FontError::Malformed("WOFF2 hmtx transform");
    let long = usize::from(crate::reader::u16_at(hhea, 34).ok_or(bad)?);
    let glyphs = usize::from(crate::reader::u16_at(maxp, 4).ok_or(bad)?);
    if long == 0 || long > glyphs || x_mins.len() < glyphs {
        return Err(bad);
    }
    let mut r = Reader::new(data);
    let flags = r.u8().ok_or(bad)?;
    let advances: Vec<u16> = (0..long)
        .map(|_| r.u16())
        .collect::<Option<_>>()
        .ok_or(bad)?;
    let lsbs: Vec<i16> = if flags & 1 == 0 {
        (0..long)
            .map(|_| r.i16())
            .collect::<Option<_>>()
            .ok_or(bad)?
    } else {
        x_mins[..long].to_vec()
    };
    let mono: Vec<i16> = if flags & 2 == 0 {
        (long..glyphs)
            .map(|_| r.i16())
            .collect::<Option<_>>()
            .ok_or(bad)?
    } else {
        x_mins[long..glyphs].to_vec()
    };
    let mut out = Vec::with_capacity(long * 4 + (glyphs - long) * 2);
    for (a, l) in advances.iter().zip(&lsbs) {
        out.extend_from_slice(&a.to_be_bytes());
        out.extend_from_slice(&l.to_be_bytes());
    }
    for l in mono {
        out.extend_from_slice(&l.to_be_bytes());
    }
    Ok(out)
}
