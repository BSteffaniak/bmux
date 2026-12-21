//! CFF (version 1) and CFF2 outlines: INDEX and DICT structures, CID-keyed fonts with
//! `FDArray` / `FDSelect`, and a Type 2 charstring interpreter including the CFF2 `blend` and
//! `vsindex` operators.
//!
//! The deprecated `seac` accented-character form of `endchar` composes the Standard
//! Encoding base and accent glyphs (through the charset). Not supported: hinting (stems and
//! masks are parsed and skipped).

use crate::outline::OutlineSink;
use crate::reader::{Reader, u16_at, u32_at};
use crate::tables::var::ItemVariationStore;

const MAX_STACK: usize = 513;
const MAX_CALL_DEPTH: usize = 10;

/// An INDEX structure.
#[derive(Debug, Clone, Copy, Default)]
struct Index<'a> {
    count: u32,
    off_size: u8,
    offsets: &'a [u8],
    data: &'a [u8],
}

impl<'a> Index<'a> {
    /// Parse at `r`, advancing past it.
    fn parse(r: &mut Reader<'a>, cff2: bool) -> Option<Self> {
        let count = if cff2 { r.u32()? } else { u32::from(r.u16()?) };
        if count == 0 {
            return Some(Self::default());
        }
        let off_size = r.u8()?;
        if !(1..=4).contains(&off_size) {
            return None;
        }
        let offsets = r.bytes((count as usize + 1) * usize::from(off_size))?;
        let mut index = Self {
            count,
            off_size,
            offsets,
            data: &[],
        };
        let last = index.offset(count)?;
        let data = r.bytes(last.checked_sub(1)?)?;
        index.data = data;
        Some(index)
    }

    fn offset(&self, i: u32) -> Option<usize> {
        let size = usize::from(self.off_size);
        let bytes = crate::reader::slice(self.offsets, i as usize * size, size)?;
        Some(
            bytes
                .iter()
                .fold(0usize, |acc, &b| (acc << 8) | usize::from(b)),
        )
    }

    fn get(&self, i: u32) -> Option<&'a [u8]> {
        if i >= self.count {
            return None;
        }
        let start = self.offset(i)?.checked_sub(1)?;
        let end = self.offset(i + 1)?.checked_sub(1)?;
        self.data.get(start..end)
    }
}

/// A parsed DICT: operator → operands.
#[derive(Debug, Clone, Default)]
struct Dict {
    entries: Vec<(u16, Vec<f64>)>,
}

impl Dict {
    fn parse(data: &[u8]) -> Self {
        let mut entries = Vec::new();
        let mut operands: Vec<f64> = Vec::new();
        let mut r = Reader::new(data);
        while let Some(b0) = r.u8() {
            match b0 {
                0..=27 => {
                    let op = if b0 == 12 {
                        match r.u8() {
                            Some(b1) => 1200 + u16::from(b1),
                            None => break,
                        }
                    } else {
                        u16::from(b0)
                    };
                    entries.push((op, std::mem::take(&mut operands)));
                }
                28 => match r.i16() {
                    Some(v) => operands.push(f64::from(v)),
                    None => break,
                },
                29 => match r.i32() {
                    Some(v) => operands.push(f64::from(v)),
                    None => break,
                },
                30 => match parse_real(&mut r) {
                    Some(v) => operands.push(v),
                    None => break,
                },
                32..=246 => operands.push(f64::from(i32::from(b0) - 139)),
                247..=250 => match r.u8() {
                    Some(b1) => {
                        operands.push(f64::from((i32::from(b0) - 247) * 256 + i32::from(b1) + 108));
                    }
                    None => break,
                },
                251..=254 => match r.u8() {
                    Some(b1) => operands.push(f64::from(
                        -(i32::from(b0) - 251) * 256 - i32::from(b1) - 108,
                    )),
                    None => break,
                },
                _ => {}
            }
            if operands.len() > MAX_STACK {
                break;
            }
        }
        Self { entries }
    }

    fn get(&self, op: u16) -> Option<&[f64]> {
        self.entries
            .iter()
            .find(|(o, _)| *o == op)
            .map(|(_, v)| v.as_slice())
    }

    fn int(&self, op: u16, i: usize) -> Option<usize> {
        let v = *self.get(op)?.get(i)?;
        if v.is_finite() && (0.0..4.0e9).contains(&v) {
            // Non-negative and bounded before conversion.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let v = v as usize;
            Some(v)
        } else {
            None
        }
    }
}

fn parse_real(r: &mut Reader<'_>) -> Option<f64> {
    let mut text = String::new();
    'outer: loop {
        let b = r.u8()?;
        for nibble in [b >> 4, b & 0xf] {
            match nibble {
                0..=9 => text.push(char::from(b'0' + nibble)),
                0xa => text.push('.'),
                0xb => text.push('E'),
                0xc => text.push_str("E-"),
                0xe => text.push('-'),
                0xf => break 'outer,
                _ => {}
            }
            if text.len() > 64 {
                return None;
            }
        }
    }
    Some(text.parse().unwrap_or(0.0))
}

/// Per-font-dict data: local subroutines.
#[derive(Debug, Clone, Copy, Default)]
struct FontDict<'a> {
    subrs: Index<'a>,
}

/// A parsed CFF or CFF2 table.
#[derive(Debug, Clone)]
pub struct Cff<'a> {
    cff2: bool,
    charstrings: Index<'a>,
    global_subrs: Index<'a>,
    fonts: Vec<FontDict<'a>>,
    fd_select: Option<&'a [u8]>,
    /// The charset (`None` for the predefined `ISOAdobe` charset).
    charset: Option<&'a [u8]>,
    /// Whether the charset is a predefined one other than `ISOAdobe` (no `seac` lookups).
    predefined_expert: bool,
    vstore: Option<ItemVariationStore<'a>>,
    /// The font matrix scale relative to 1/1000 em (usually 1).
    pub font_matrix: Option<[f64; 6]>,
}

fn font_dict<'a>(data: &'a [u8], dict: &Dict, cff2: bool) -> FontDict<'a> {
    let mut out = FontDict::default();
    let (Some(size), Some(offset)) = (dict.int(18, 0), dict.int(18, 1)) else {
        return out;
    };
    let Some(private) = crate::reader::slice(data, offset, size) else {
        return out;
    };
    let private_dict = Dict::parse(private);
    if let Some(subrs) = private_dict.int(19, 0) {
        let mut r = Reader::at(data, offset + subrs);
        out.subrs = Index::parse(&mut r, cff2).unwrap_or_default();
    }
    out
}

impl<'a> Cff<'a> {
    /// Parse a `CFF ` table.
    #[must_use]
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let header_size = *data.get(2)?;
        let mut r = Reader::at(data, usize::from(header_size));
        let _names = Index::parse(&mut r, false)?;
        let top_dicts = Index::parse(&mut r, false)?;
        let _strings = Index::parse(&mut r, false)?;
        let global_subrs = Index::parse(&mut r, false)?;
        let top = Dict::parse(top_dicts.get(0)?);
        Self::finish(data, &top, global_subrs, false)
    }

    /// Parse a `CFF2` table.
    #[must_use]
    pub fn parse_cff2(data: &'a [u8]) -> Option<Self> {
        if *data.first()? != 2 {
            return None;
        }
        let header_size = usize::from(*data.get(2)?);
        let top_len = usize::from(u16_at(data, 3)?);
        let top = Dict::parse(crate::reader::slice(data, header_size, top_len)?);
        let mut r = Reader::at(data, header_size + top_len);
        let global_subrs = Index::parse(&mut r, true)?;
        Self::finish(data, &top, global_subrs, true)
    }

    fn finish(data: &'a [u8], top: &Dict, global_subrs: Index<'a>, cff2: bool) -> Option<Self> {
        let mut r = Reader::at(data, top.int(17, 0)?);
        let charstrings = Index::parse(&mut r, cff2)?;
        let mut fonts = Vec::new();
        if let Some(fd_array) = top.int(1236, 0) {
            let mut r = Reader::at(data, fd_array);
            let array = Index::parse(&mut r, cff2)?;
            for i in 0..array.count.min(256) {
                let dict = Dict::parse(array.get(i).unwrap_or(&[]));
                fonts.push(font_dict(data, &dict, cff2));
            }
        } else {
            fonts.push(font_dict(data, top, cff2));
        }
        let fd_select = top.int(1237, 0).and_then(|o| data.get(o..));
        let charset_offset = if cff2 { 0 } else { top.int(15, 0).unwrap_or(0) };
        let charset = (charset_offset > 2)
            .then(|| data.get(charset_offset..))
            .flatten();
        let predefined_expert = matches!(charset_offset, 1 | 2);
        let vstore = top
            .int(24, 0)
            .and_then(|o| data.get(o + 2..))
            .map(ItemVariationStore::new);
        let font_matrix = top
            .get(1207)
            .and_then(|m| (m.len() == 6).then(|| [m[0], m[1], m[2], m[3], m[4], m[5]]));
        Some(Self {
            cff2,
            charstrings,
            global_subrs,
            fonts,
            fd_select,
            charset,
            predefined_expert,
            vstore,
            font_matrix,
        })
    }

    /// Number of glyphs.
    #[must_use]
    pub const fn glyph_count(&self) -> u32 {
        self.charstrings.count
    }

    fn fd_index(&self, glyph: u16) -> usize {
        let Some(sel) = self.fd_select else {
            return 0;
        };
        let g = u32::from(glyph);
        let found = match sel.first() {
            Some(0) => sel.get(1 + usize::from(glyph)).map(|&f| usize::from(f)),
            Some(3) => {
                let n = u16_at(sel, 1).unwrap_or(0);
                let mut out = None;
                for i in 0..usize::from(n) {
                    let first = u16_at(sel, 3 + i * 3).map(u32::from);
                    let next = u16_at(sel, 6 + i * 3).map(u32::from);
                    if let (Some(first), Some(next)) = (first, next)
                        && g >= first
                        && g < next
                    {
                        out = sel.get(5 + i * 3).map(|&f| usize::from(f));
                        break;
                    }
                }
                out
            }
            Some(4) => {
                let n = u32_at(sel, 1).unwrap_or(0).min(1 << 16);
                let mut out = None;
                for i in 0..n as usize {
                    let first = u32_at(sel, 5 + i * 6);
                    let next = u32_at(sel, 11 + i * 6);
                    if let (Some(first), Some(next)) = (first, next)
                        && g >= first
                        && g < next
                    {
                        out = u16_at(sel, 9 + i * 6).map(usize::from);
                        break;
                    }
                }
                out
            }
            _ => None,
        };
        found.unwrap_or(0)
    }

    /// Draw `glyph` at normalized `coords` (CFF2 only) into `sink`.
    ///
    /// Returns `None` when the charstring is malformed (partial output may have been drawn).
    pub fn outline(&self, glyph: u16, coords: &[f32], sink: &mut impl OutlineSink) -> Option<()> {
        let (result, seac) = self.run_glyph(glyph, coords, sink);
        if let Some([adx, ady, bchar, achar]) = seac {
            // `seac`: the base and accent glyphs of Standard Encoding codes, the accent
            // moved by (adx, ady).
            let base = self.glyph_for_code(bchar)?;
            let accent = self.glyph_for_code(achar)?;
            self.run_glyph(base, coords, sink).0?;
            #[allow(clippy::cast_possible_truncation)] // Charstring coordinates.
            let mut shifted = Shifted {
                sink,
                dx: adx as f32,
                dy: ady as f32,
            };
            self.run_glyph(accent, coords, &mut shifted).0?;
        }
        result
    }

    /// Run one charstring; returns the result and any `seac` operands.
    fn run_glyph(
        &self,
        glyph: u16,
        coords: &[f32],
        sink: &mut impl OutlineSink,
    ) -> (Option<()>, Option<[f64; 4]>) {
        let Some(charstring) = self.charstrings.get(u32::from(glyph)) else {
            return (None, None);
        };
        let fd = self
            .fonts
            .get(self.fd_index(glyph))
            .copied()
            .unwrap_or_default();
        let mut machine = Machine {
            cff: self,
            local: fd.subrs,
            coords,
            stack: Vec::with_capacity(48),
            stems: 0,
            width_parsed: self.cff2,
            x: 0.0,
            y: 0.0,
            open: false,
            vsindex: 0,
            scalars: None,
            transient: [0.0; 32],
            done: false,
            seac: None,
        };
        let result = machine.run(charstring, 0, sink);
        if machine.open {
            sink.close();
        }
        (result, machine.seac)
    }

    /// The glyph whose charset name is Standard Encoding `code`.
    fn glyph_for_code(&self, code: f64) -> Option<u16> {
        if self.predefined_expert || !(0.0..256.0).contains(&code) {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Checked range.
        let sid = standard_encoding_sid(code as u8)?;
        let Some(charset) = self.charset else {
            // ISOAdobe: glyph i has SID i.
            return (u32::from(sid) < self.charstrings.count).then_some(sid);
        };
        let count = self.charstrings.count;
        let mut r = Reader::new(charset);
        let format = r.u8()?;
        let mut glyph: u32 = 1;
        while glyph < count {
            match format {
                0 => {
                    if r.u16()? == sid {
                        return u16::try_from(glyph).ok();
                    }
                    glyph += 1;
                }
                1 | 2 => {
                    let first = r.u16()?;
                    let left = if format == 1 {
                        u16::from(r.u8()?)
                    } else {
                        r.u16()?
                    };
                    if sid >= first && sid - first <= left {
                        return u16::try_from(glyph + u32::from(sid - first)).ok();
                    }
                    glyph += u32::from(left) + 1;
                }
                _ => return None,
            }
        }
        None
    }
}

const fn bias(count: u32) -> i32 {
    if count < 1240 {
        107
    } else if count < 33900 {
        1131
    } else {
        32768
    }
}

struct Machine<'a, 'b> {
    cff: &'b Cff<'a>,
    local: Index<'a>,
    coords: &'b [f32],
    stack: Vec<f64>,
    stems: usize,
    width_parsed: bool,
    x: f64,
    y: f64,
    open: bool,
    vsindex: u16,
    scalars: Option<Vec<f32>>,
    transient: [f64; 32],
    done: bool,
    /// `seac` operands (adx, ady, base code, accent code).
    seac: Option<[f64; 4]>,
}

#[allow(clippy::cast_possible_truncation)] // Charstring coordinates convert to f32 output.
impl Machine<'_, '_> {
    fn width(&mut self, expected_even: bool) {
        if !self.width_parsed {
            self.width_parsed = true;
            if (self.stack.len() % 2 == 1) == expected_even && !self.stack.is_empty() {
                self.stack.remove(0);
            }
        }
    }

    fn move_to(&mut self, dx: f64, dy: f64, sink: &mut impl OutlineSink) {
        if self.open {
            sink.close();
        }
        self.x += dx;
        self.y += dy;
        sink.move_to(self.x as f32, self.y as f32);
        self.open = true;
    }

    fn line_to(&mut self, dx: f64, dy: f64, sink: &mut impl OutlineSink) {
        self.x += dx;
        self.y += dy;
        sink.line_to(self.x as f32, self.y as f32);
    }

    #[allow(clippy::many_single_char_names, clippy::too_many_arguments)]
    fn curve_to(
        &mut self,
        a: f64,
        b: f64,
        c: f64,
        d: f64,
        e: f64,
        f: f64,
        sink: &mut impl OutlineSink,
    ) {
        let (x1, y1) = (self.x + a, self.y + b);
        let (x2, y2) = (x1 + c, y1 + d);
        self.x = x2 + e;
        self.y = y2 + f;
        sink.curve_to(
            x1 as f32,
            y1 as f32,
            x2 as f32,
            y2 as f32,
            self.x as f32,
            self.y as f32,
        );
    }

    fn blend(&mut self) -> Option<()> {
        let n = usize::try_from(self.stack.pop()? as i64).ok()?;
        if self.scalars.is_none() {
            let scalars = self
                .cff
                .vstore
                .map(|v| v.region_scalars(self.vsindex, self.coords))
                .unwrap_or_default();
            self.scalars = Some(scalars);
        }
        let scalars = self.scalars.as_deref().unwrap_or(&[]);
        let k = scalars.len();
        let total = n.checked_mul(k + 1)?;
        if total > self.stack.len() {
            return None;
        }
        let base = self.stack.len() - total;
        for i in 0..n {
            let mut v = self.stack[base + i];
            for (j, &s) in scalars.iter().enumerate() {
                v = self.stack[base + n + i * k + j].mul_add(f64::from(s), v);
            }
            self.stack[base + i] = v;
        }
        self.stack.truncate(base + n);
        Some(())
    }

    #[allow(clippy::too_many_lines)] // One match arm per Type 2 operator.
    fn run(&mut self, code: &[u8], depth: usize, sink: &mut impl OutlineSink) -> Option<()> {
        if depth > MAX_CALL_DEPTH {
            return None;
        }
        let mut r = Reader::new(code);
        while let Some(b0) = r.u8() {
            if self.done {
                return Some(());
            }
            if self.stack.len() > MAX_STACK {
                return None;
            }
            match b0 {
                28 => self.stack.push(f64::from(r.i16()?)),
                32..=246 => self.stack.push(f64::from(i32::from(b0) - 139)),
                247..=250 => {
                    let b1 = r.u8()?;
                    self.stack
                        .push(f64::from((i32::from(b0) - 247) * 256 + i32::from(b1) + 108));
                }
                251..=254 => {
                    let b1 = r.u8()?;
                    self.stack.push(f64::from(
                        -(i32::from(b0) - 251) * 256 - i32::from(b1) - 108,
                    ));
                }
                255 => self.stack.push(f64::from(r.i32()?) / 65536.0),
                1 | 3 | 18 | 23 => {
                    self.width(true);
                    self.stems += self.stack.len() / 2;
                    self.stack.clear();
                }
                19 | 20 => {
                    self.width(true);
                    self.stems += self.stack.len() / 2;
                    self.stack.clear();
                    r.skip(self.stems.div_ceil(8));
                }
                21 => {
                    self.width(true);
                    let (dx, dy) = (*self.stack.first()?, *self.stack.get(1)?);
                    self.stack.clear();
                    self.move_to(dx, dy, sink);
                }
                22 => {
                    self.width(false);
                    let dx = *self.stack.first()?;
                    self.stack.clear();
                    self.move_to(dx, 0.0, sink);
                }
                4 => {
                    self.width(false);
                    let dy = *self.stack.first()?;
                    self.stack.clear();
                    self.move_to(0.0, dy, sink);
                }
                5 => {
                    let args = std::mem::take(&mut self.stack);
                    for pair in args.as_chunks::<2>().0 {
                        self.line_to(pair[0], pair[1], sink);
                    }
                }
                6 | 7 => {
                    let args = std::mem::take(&mut self.stack);
                    let mut horizontal = b0 == 6;
                    for &v in &args {
                        if horizontal {
                            self.line_to(v, 0.0, sink);
                        } else {
                            self.line_to(0.0, v, sink);
                        }
                        horizontal = !horizontal;
                    }
                }
                8 => {
                    let args = std::mem::take(&mut self.stack);
                    for c in args.as_chunks::<6>().0 {
                        self.curve_to(c[0], c[1], c[2], c[3], c[4], c[5], sink);
                    }
                }
                24 => {
                    let args = std::mem::take(&mut self.stack);
                    if args.len() < 8 {
                        return None;
                    }
                    let curves = (args.len() - 2) / 6;
                    for c in args.as_chunks::<6>().0.iter().take(curves) {
                        self.curve_to(c[0], c[1], c[2], c[3], c[4], c[5], sink);
                    }
                    let n = args.len();
                    self.line_to(args[n - 2], args[n - 1], sink);
                }
                25 => {
                    let args = std::mem::take(&mut self.stack);
                    if args.len() < 8 {
                        return None;
                    }
                    let lines = (args.len() - 6) / 2;
                    for p in args.as_chunks::<2>().0.iter().take(lines) {
                        self.line_to(p[0], p[1], sink);
                    }
                    let c = &args[lines * 2..];
                    self.curve_to(c[0], c[1], c[2], c[3], c[4], c[5], sink);
                }
                26 => {
                    let mut args = std::mem::take(&mut self.stack);
                    let mut dx1 = if args.len() % 4 == 1 {
                        args.remove(0)
                    } else {
                        0.0
                    };
                    for c in args.as_chunks::<4>().0 {
                        self.curve_to(dx1, c[0], c[1], c[2], 0.0, c[3], sink);
                        dx1 = 0.0;
                    }
                }
                27 => {
                    let mut args = std::mem::take(&mut self.stack);
                    let mut dy1 = if args.len() % 4 == 1 {
                        args.remove(0)
                    } else {
                        0.0
                    };
                    for c in args.as_chunks::<4>().0 {
                        self.curve_to(c[0], dy1, c[1], c[2], c[3], 0.0, sink);
                        dy1 = 0.0;
                    }
                }
                30 | 31 => {
                    let args = std::mem::take(&mut self.stack);
                    let mut vertical = b0 == 30;
                    let mut i = 0;
                    while i + 4 <= args.len() {
                        let last = i + 4 == args.len() - 1;
                        let extra = if last { args[i + 4] } else { 0.0 };
                        let c = &args[i..i + 4];
                        if vertical {
                            self.curve_to(0.0, c[0], c[1], c[2], c[3], extra, sink);
                        } else {
                            self.curve_to(c[0], 0.0, c[1], c[2], extra, c[3], sink);
                        }
                        vertical = !vertical;
                        i += if last { 5 } else { 4 };
                    }
                }
                10 | 29 => {
                    let index = self.stack.pop()?;
                    let (subrs, count) = if b0 == 10 {
                        (self.local, self.local.count)
                    } else {
                        (self.cff.global_subrs, self.cff.global_subrs.count)
                    };
                    let i = i64::from(bias(count)) + index as i64;
                    let sub = subrs.get(u32::try_from(i).ok()?)?;
                    self.run(sub, depth + 1, sink)?;
                }
                11 => return Some(()),
                14 => {
                    if !self.cff.cff2 {
                        if !self.width_parsed {
                            self.width_parsed = true;
                            if self.stack.len() == 1 || self.stack.len() == 5 {
                                self.stack.remove(0);
                            }
                        }
                        if self.stack.len() == 4 {
                            self.seac =
                                Some([self.stack[0], self.stack[1], self.stack[2], self.stack[3]]);
                        }
                        self.stack.clear();
                        self.done = true;
                        return Some(());
                    }
                }
                15 => {
                    let v = self.stack.pop()?;
                    self.vsindex = u16::try_from(v as i64).ok()?;
                    self.scalars = None;
                    self.stack.clear();
                }
                16 => self.blend()?,
                12 => {
                    let b1 = r.u8()?;
                    self.escape(b1, sink)?;
                }
                _ => {
                    // Reserved operators clear the stack.
                    self.stack.clear();
                }
            }
        }
        Some(())
    }

    #[allow(clippy::too_many_lines)] // Flex and arithmetic operators.
    fn escape(&mut self, op: u8, sink: &mut impl OutlineSink) -> Option<()> {
        let s = &mut self.stack;
        match op {
            35 => {
                let a = std::mem::take(s);
                if a.len() < 12 {
                    return None;
                }
                self.curve_to(a[0], a[1], a[2], a[3], a[4], a[5], sink);
                self.curve_to(a[6], a[7], a[8], a[9], a[10], a[11], sink);
            }
            34 => {
                let a = std::mem::take(s);
                if a.len() < 7 {
                    return None;
                }
                let y0 = self.y;
                self.curve_to(a[0], 0.0, a[1], a[2], a[3], 0.0, sink);
                let dy = y0 - self.y;
                self.curve_to(a[4], 0.0, a[5], dy, a[6], 0.0, sink);
            }
            36 => {
                let a = std::mem::take(s);
                if a.len() < 9 {
                    return None;
                }
                self.curve_to(a[0], a[1], a[2], a[3], a[4], 0.0, sink);
                let dy = -(a[1] + a[3] + a[7]);
                self.curve_to(a[5], 0.0, a[6], a[7], a[8], dy, sink);
            }
            37 => {
                let a = std::mem::take(s);
                if a.len() < 11 {
                    return None;
                }
                let dx = a[0] + a[2] + a[4] + a[6] + a[8];
                let dy = a[1] + a[3] + a[5] + a[7] + a[9];
                let (lx, ly) = if dx.abs() > dy.abs() {
                    (a[10], -dy)
                } else {
                    (-dx, a[10])
                };
                self.curve_to(a[0], a[1], a[2], a[3], a[4], a[5], sink);
                self.curve_to(a[6], a[7], a[8], a[9], lx, ly, sink);
            }
            9 => {
                let v = s.pop()?;
                s.push(v.abs());
            }
            10 | 11 | 24 | 12 => {
                let b = s.pop()?;
                let a = s.pop()?;
                s.push(match op {
                    10 => a + b,
                    11 => a - b,
                    24 => a * b,
                    _ => {
                        if b == 0.0 {
                            0.0
                        } else {
                            a / b
                        }
                    }
                });
            }
            14 => {
                let v = s.pop()?;
                s.push(-v);
            }
            26 => {
                let v = s.pop()?;
                s.push(v.max(0.0).sqrt());
            }
            18 => {
                s.pop()?;
            }
            27 => {
                let v = *s.last()?;
                s.push(v);
            }
            28 => {
                let n = s.len();
                if n < 2 {
                    return None;
                }
                s.swap(n - 1, n - 2);
            }
            29 => {
                let i = s.pop()? as i64;
                let n = s.len();
                let i = usize::try_from(i.max(0)).ok()?;
                let v = *s.get(n.checked_sub(1 + i)?)?;
                s.push(v);
            }
            30 => {
                let j = s.pop()? as i64;
                let n = usize::try_from(s.pop()? as i64).ok()?;
                if n == 0 || n > s.len() {
                    return None;
                }
                let start = s.len() - n;
                let shift = usize::try_from(j.rem_euclid(i64::try_from(n).ok()?)).ok()?;
                s[start..].rotate_right(shift);
            }
            3 | 4 | 15 => {
                let b = s.pop()?;
                let a = s.pop()?;
                let v = match op {
                    3 => a != 0.0 && b != 0.0,
                    4 => a != 0.0 || b != 0.0,
                    _ => (a - b).abs() < f64::EPSILON,
                };
                s.push(if v { 1.0 } else { 0.0 });
            }
            5 => {
                let a = s.pop()?;
                s.push(if a == 0.0 { 1.0 } else { 0.0 });
            }
            22 => {
                let v2 = s.pop()?;
                let v1 = s.pop()?;
                let s2 = s.pop()?;
                let s1 = s.pop()?;
                s.push(if v1 <= v2 { s1 } else { s2 });
            }
            23 => s.push(0.5),
            20 => {
                let i = s.pop()? as i64;
                let v = s.pop()?;
                if let Some(slot) = usize::try_from(i)
                    .ok()
                    .and_then(|i| self.transient.get_mut(i))
                {
                    *slot = v;
                }
            }
            21 => {
                let i = s.pop()? as i64;
                let v = usize::try_from(i)
                    .ok()
                    .and_then(|i| self.transient.get(i))
                    .copied()
                    .unwrap_or(0.0);
                s.push(v);
            }
            _ => s.clear(),
        }
        Some(())
    }
}

/// A sink that offsets everything drawn into it.
struct Shifted<'s, S: OutlineSink> {
    sink: &'s mut S,
    dx: f32,
    dy: f32,
}

impl<S: OutlineSink> OutlineSink for Shifted<'_, S> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.sink.move_to(x + self.dx, y + self.dy);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.sink.line_to(x + self.dx, y + self.dy);
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.sink
            .quad_to(cx + self.dx, cy + self.dy, x + self.dx, y + self.dy);
    }

    fn curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        self.sink.curve_to(
            c1x + self.dx,
            c1y + self.dy,
            c2x + self.dx,
            c2y + self.dy,
            x + self.dx,
            y + self.dy,
        );
    }

    fn close(&mut self) {
        self.sink.close();
    }
}

/// The string id of Standard Encoding `code` (CFF specification, appendix B).
fn standard_encoding_sid(code: u8) -> Option<u16> {
    const HIGH: [(u8, u16); 54] = [
        (161, 96),
        (162, 97),
        (163, 98),
        (164, 99),
        (165, 100),
        (166, 101),
        (167, 102),
        (168, 103),
        (169, 104),
        (170, 105),
        (171, 106),
        (172, 107),
        (173, 108),
        (174, 109),
        (175, 110),
        (177, 111),
        (178, 112),
        (179, 113),
        (180, 114),
        (182, 115),
        (183, 116),
        (184, 117),
        (185, 118),
        (186, 119),
        (187, 120),
        (188, 121),
        (189, 122),
        (191, 123),
        (193, 124),
        (194, 125),
        (195, 126),
        (196, 127),
        (197, 128),
        (198, 129),
        (199, 130),
        (200, 131),
        (202, 132),
        (203, 133),
        (205, 134),
        (206, 135),
        (207, 136),
        (208, 137),
        (225, 138),
        (227, 139),
        (232, 140),
        (233, 141),
        (234, 142),
        (235, 143),
        (241, 144),
        (245, 145),
        (248, 146),
        (249, 147),
        (250, 148),
        (251, 149),
    ];
    match code {
        32..=126 => Some(u16::from(code) - 31),
        _ => HIGH.iter().find(|&&(c, _)| c == code).map(|&(_, sid)| sid),
    }
}

#[cfg(test)]
mod tests {
    use super::Cff;
    use crate::outline::Path;

    /// A minimal CFF: .notdef, A (SID 34), acute (SID 125) and a `seac` composite.
    fn seac_font() -> Vec<u8> {
        let int5 = |v: u32| {
            let b = v.to_be_bytes();
            [0x1D, b[0], b[1], b[2], b[3]]
        };
        let mut top = Vec::new();
        top.extend(int5(42));
        top.push(15); // charset
        top.extend(int5(49));
        top.push(17); // CharStrings
        top.extend(int5(0));
        top.extend(int5(87));
        top.push(18); // Private
        let mut out = vec![1, 0, 4, 1]; // header
        out.extend([0, 1, 1, 1, 2, b'A']); // Name INDEX
        out.extend([0, 1, 1, 1, 1 + u8::try_from(top.len()).unwrap()]);
        out.extend(&top); // Top DICT INDEX
        out.extend([0, 0, 0, 0]); // String and Global Subr INDEXes
        assert_eq!(out.len(), 42);
        out.extend([0, 0x00, 0x22, 0x00, 0x7D, 0x01, 0x2C]); // charset format 0
        let glyphs: [&[u8]; 4] = [
            &[0x0E],
            &[0x8B, 0x8B, 0x15, 0xEF, 0x8B, 0x05, 0x8B, 0xEF, 0x05, 0x0E],
            &[0x95, 0x8B, 0x15, 0x9F, 0x8B, 0x05, 0x8B, 0x9F, 0x05, 0x0E],
            // 50 200 65 194 endchar
            &[0xBD, 0x1C, 0x00, 0xC8, 0xCC, 0x1C, 0x00, 0xC2, 0x0E],
        ];
        out.extend([0, 4, 1]);
        let mut offset = 1u8;
        out.push(offset);
        for g in glyphs {
            offset += u8::try_from(g.len()).unwrap();
            out.push(offset);
        }
        for g in glyphs {
            out.extend(g);
        }
        assert_eq!(out.len(), 87);
        out
    }

    #[test]
    fn seac_composes_base_and_accent() {
        let data = seac_font();
        let cff = Cff::parse(&data).unwrap();
        let mut path = Path::new();
        cff.outline(3, &[], &mut path).unwrap();
        // The base spans 0..100; the accent (10..30, 0..20) moves by (50, 200).
        assert_eq!(path.control_bounds(), Some([0.0, 0.0, 100.0, 220.0]));
    }
}
