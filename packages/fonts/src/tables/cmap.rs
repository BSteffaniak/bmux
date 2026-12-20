//! Character to glyph mapping (`cmap`): formats 0, 4, 6, 10, 12 and 13 for code points and
//! format 14 for Unicode variation sequences.

use crate::reader::{Reader, u16_at, u32_at};

/// A selected Unicode subtable of a `cmap` table plus its variation-sequence subtable.
#[derive(Debug, Clone, Copy, Default)]
pub struct Cmap<'a> {
    subtable: Option<&'a [u8]>,
    /// True for a Windows Symbol (3,0) subtable: code points are offset into U+F000.
    symbol: bool,
    variations: Option<&'a [u8]>,
}

/// The result of a variation-sequence lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariantGlyph {
    /// Use the glyph the base character maps to by default.
    UseDefault,
    /// Use this glyph.
    Glyph(u16),
}

impl<'a> Cmap<'a> {
    /// Choose the best Unicode subtable: full-repertoire (3,10) / (0,4) / (0,6) first, then
    /// BMP (3,1) / (0,3) / other Unicode, then Windows Symbol (3,0), then Mac Roman (1,0).
    #[must_use]
    pub fn parse(data: &'a [u8]) -> Self {
        let mut out = Self::default();
        let mut r = Reader::new(data);
        let (Some(_), Some(count)) = (r.u16(), r.u16()) else {
            return out;
        };
        let mut best: Option<(u8, &'a [u8], bool)> = None;
        for _ in 0..count {
            let (Some(platform), Some(encoding), Some(offset)) = (r.u16(), r.u16(), r.u32()) else {
                break;
            };
            let Some(sub) = data.get(offset as usize..) else {
                continue;
            };
            let Some(format) = u16_at(sub, 0) else {
                continue;
            };
            if format == 14 {
                if platform == 0 && encoding == 5 {
                    out.variations = Some(sub);
                }
                continue;
            }
            if !matches!(format, 0 | 4 | 6 | 10 | 12 | 13) {
                continue;
            }
            let full = matches!(format, 10 | 12 | 13);
            let rank = match (platform, encoding) {
                (3, 10) | (0, 4 | 6) if full => 0,
                (0, 3) | (3, 1) => 1,
                (0, _) => 2,
                (3, 0) => 3,
                (1, 0) => 4,
                _ => continue,
            };
            // A format 13 "last resort" table only when nothing else exists.
            let rank = if format == 13 { 5 } else { rank };
            if best.is_none_or(|(b, _, _)| rank < b) {
                best = Some((rank, sub, platform == 3 && encoding == 0));
            }
        }
        if let Some((_, sub, symbol)) = best {
            out.subtable = Some(sub);
            out.symbol = symbol;
        }
        out
    }

    /// Whether a usable subtable exists.
    #[must_use]
    pub const fn is_present(&self) -> bool {
        self.subtable.is_some()
    }

    /// The glyph for `cp`, 0 when unmapped.
    #[must_use]
    pub fn map(&self, cp: u32) -> u16 {
        let Some(sub) = self.subtable else {
            return 0;
        };
        let glyph = lookup(sub, cp).unwrap_or(0);
        if glyph == 0 && self.symbol && cp < 0x100 {
            return lookup(sub, 0xF000 + cp).unwrap_or(0);
        }
        glyph
    }

    /// The glyph for the variation sequence `cp` + `selector` (format 14).
    #[allow(clippy::many_single_char_names)] // Short names mirror the format 14 spec.
    #[must_use]
    pub fn map_variant(&self, cp: u32, selector: u32) -> Option<VariantGlyph> {
        let data = self.variations?;
        let count = u32_at(data, 6)?;
        // Records are sorted by selector: binary search.
        let (mut lo, mut hi) = (0u32, count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let at = 10 + mid as usize * 11;
            let mut r = Reader::at(data, at);
            let vs = r.u24()?;
            match vs.cmp(&selector) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let default_off = r.u32()? as usize;
                    let non_default_off = r.u32()? as usize;
                    if default_off != 0 {
                        let mut d = Reader::at(data, default_off);
                        let n = d.u32()?;
                        for _ in 0..n.min(1 << 20) {
                            let start = d.u24()?;
                            let extra = u32::from(d.u8()?);
                            if cp >= start && cp <= start + extra {
                                return Some(VariantGlyph::UseDefault);
                            }
                        }
                    }
                    if non_default_off != 0 {
                        let mut d = Reader::at(data, non_default_off);
                        let n = d.u32()?;
                        for _ in 0..n.min(1 << 20) {
                            let u = d.u24()?;
                            let g = d.u16()?;
                            if u == cp {
                                return Some(VariantGlyph::Glyph(g));
                            }
                        }
                    }
                    return None;
                }
            }
        }
        None
    }

    /// Call `f(start, end, first_glyph_or_0)` for each mapped code point range (inclusive).
    /// Used to build Unicode coverage; ranges may overlap or be unsorted.
    pub fn for_each_range(&self, mut f: impl FnMut(u32, u32)) {
        let Some(sub) = self.subtable else {
            return;
        };
        let Some(format) = u16_at(sub, 0) else {
            return;
        };
        match format {
            0 => {
                for cp in 0..256u32 {
                    if sub.get(6 + cp as usize).is_some_and(|&g| g != 0) {
                        f(cp, cp);
                    }
                }
            }
            4 => {
                let segs = usize::from(u16_at(sub, 6).unwrap_or(0) / 2);
                for i in 0..segs {
                    let (Some(end), Some(start)) =
                        (u16_at(sub, 14 + i * 2), u16_at(sub, 16 + segs * 2 + i * 2))
                    else {
                        break;
                    };
                    if start == 0xFFFF || start > end {
                        continue;
                    }
                    for cp in u32::from(start)..=u32::from(end) {
                        if self.map(cp) != 0 {
                            f(cp, cp);
                        }
                    }
                }
            }
            6 => {
                let first = u32::from(u16_at(sub, 6).unwrap_or(0));
                let count = u32::from(u16_at(sub, 8).unwrap_or(0));
                for i in 0..count {
                    if u16_at(sub, 10 + i as usize * 2).is_some_and(|g| g != 0) {
                        f(first + i, first + i);
                    }
                }
            }
            10 => {
                let first = u32_at(sub, 12).unwrap_or(0);
                let count = u32_at(sub, 16).unwrap_or(0).min(1 << 20);
                for i in 0..count {
                    if u16_at(sub, 20 + i as usize * 2).is_some_and(|g| g != 0) {
                        f(first + i, first + i);
                    }
                }
            }
            12 | 13 => {
                let groups = u32_at(sub, 12).unwrap_or(0).min(1 << 20);
                for i in 0..groups as usize {
                    let at = 16 + i * 12;
                    let (Some(start), Some(end), Some(glyph)) =
                        (u32_at(sub, at), u32_at(sub, at + 4), u32_at(sub, at + 8))
                    else {
                        break;
                    };
                    if start > end || end > 0x10_FFFF {
                        continue;
                    }
                    let first = if format == 12 { glyph } else { 1 };
                    if format == 12 && glyph == 0 {
                        if start < end {
                            f(start + 1, end);
                        }
                    } else if first != 0 {
                        f(start, end);
                    }
                }
            }
            _ => {}
        }
    }
}

fn lookup(sub: &[u8], cp: u32) -> Option<u16> {
    match u16_at(sub, 0)? {
        0 => {
            if cp < 256 {
                sub.get(6 + cp as usize).map(|&g| u16::from(g))
            } else {
                None
            }
        }
        4 => format4(sub, cp),
        6 => {
            let first = u32::from(u16_at(sub, 6)?);
            let count = u32::from(u16_at(sub, 8)?);
            let i = cp.checked_sub(first)?;
            if i < count {
                u16_at(sub, 10 + i as usize * 2)
            } else {
                None
            }
        }
        10 => {
            let first = u32_at(sub, 12)?;
            let count = u32_at(sub, 16)?;
            let i = cp.checked_sub(first)?;
            if i < count {
                u16_at(sub, 20 + i as usize * 2)
            } else {
                None
            }
        }
        format @ (12 | 13) => {
            let groups = u32_at(sub, 12)?;
            let (mut lo, mut hi) = (0u32, groups);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let at = 16 + mid as usize * 12;
                let start = u32_at(sub, at)?;
                let end = u32_at(sub, at + 4)?;
                if cp < start {
                    hi = mid;
                } else if cp > end {
                    lo = mid + 1;
                } else {
                    let glyph = u32_at(sub, at + 8)?;
                    let glyph = if format == 12 {
                        glyph.checked_add(cp - start)?
                    } else {
                        glyph
                    };
                    return u16::try_from(glyph).ok();
                }
            }
            None
        }
        _ => None,
    }
}

fn format4(sub: &[u8], cp: u32) -> Option<u16> {
    let cp = u16::try_from(cp).ok()?;
    let segs = usize::from(u16_at(sub, 6)? / 2);
    let ends = 14;
    let starts = ends + segs * 2 + 2;
    let deltas = starts + segs * 2;
    let ranges = deltas + segs * 2;
    let (mut lo, mut hi) = (0usize, segs);
    while lo < hi {
        let mid = usize::midpoint(lo, hi);
        let end = u16_at(sub, ends + mid * 2)?;
        if end < cp {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= segs {
        return None;
    }
    let i = lo;
    let start = u16_at(sub, starts + i * 2)?;
    if cp < start {
        return None;
    }
    let delta = u16_at(sub, deltas + i * 2)?;
    let range_offset = u16_at(sub, ranges + i * 2)?;
    if range_offset == 0 {
        return Some(cp.wrapping_add(delta));
    }
    let at = ranges + i * 2 + usize::from(range_offset) + usize::from(cp - start) * 2;
    let glyph = u16_at(sub, at)?;
    if glyph == 0 {
        Some(0)
    } else {
        Some(glyph.wrapping_add(delta))
    }
}
