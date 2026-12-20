//! Colour bitmap glyphs: `sbix` (Apple) and `CBLC` / `CBDT` (Google).
//!
//! Lookups return the embedded image bytes (usually PNG) with placement metrics; decoding
//! the image is left to the caller (for example `bmux_raster`). Monochrome and greyscale
//! `CBDT` image formats (1-9) are reported with [`ImageFormat::Other`].

use crate::reader::{Reader, Tag, u16_at, u32_at};

/// The encoding of a bitmap glyph's image data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// PNG.
    Png,
    /// JPEG.
    Jpeg,
    /// TIFF.
    Tiff,
    /// Another `sbix` graphic type or a non-PNG `CBDT` format.
    Other(Tag),
}

/// A bitmap glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitmapGlyph<'a> {
    /// Pixels per em of the strike the image was designed for.
    pub ppem: u16,
    /// Image encoding.
    pub format: ImageFormat,
    /// Encoded image bytes.
    pub data: &'a [u8],
    /// Horizontal offset of the image's left edge from the glyph origin, in strike pixels.
    pub x: i16,
    /// Vertical offset of the image's top edge above the baseline, in strike pixels
    /// (`sbix` reports the bottom-left origin; it is converted using the image height when
    /// known, otherwise the bottom edge is given and `height` is 0).
    pub y: i16,
    /// Image width in pixels, when the metrics record it (0 for `sbix`).
    pub width: u16,
    /// Image height in pixels, when the metrics record it (0 for `sbix`).
    pub height: u16,
}

/// The `sbix` image for `glyph` best suited to `ppem` (the smallest strike at least that
/// large, else the largest). `dupe` records are followed once.
#[must_use]
pub fn sbix_glyph(sbix: &[u8], glyph: u16, glyph_count: u16, ppem: u16) -> Option<BitmapGlyph<'_>> {
    let count = u32_at(sbix, 4)?.min(256);
    let mut strikes: Vec<(u16, usize)> = (0..count as usize)
        .filter_map(|i| {
            let off = u32_at(sbix, 8 + i * 4)? as usize;
            Some((u16_at(sbix, off)?, off))
        })
        .collect();
    strikes.sort_unstable();
    let pick = strikes
        .iter()
        .find(|(p, _)| *p >= ppem)
        .or_else(|| strikes.last())
        .copied()?;
    let (strike_ppem, offset) = pick;
    let strike = sbix.get(offset..)?;
    let mut g = glyph;
    for _ in 0..2 {
        if g >= glyph_count {
            return None;
        }
        let start = u32_at(strike, 4 + usize::from(g) * 4)? as usize;
        let end = u32_at(strike, 8 + usize::from(g) * 4)? as usize;
        if end <= start + 8 {
            return None;
        }
        let data = strike.get(start..end)?;
        let mut r = Reader::new(data);
        let x = r.i16()?;
        let y = r.i16()?;
        let kind = r.tag()?;
        let body = r.rest();
        if kind == Tag::new(b"dupe") {
            g = u16_at(body, 0)?;
            continue;
        }
        let format = match &kind.0 {
            b"png " => ImageFormat::Png,
            b"jpg " => ImageFormat::Jpeg,
            b"tiff" => ImageFormat::Tiff,
            _ => ImageFormat::Other(kind),
        };
        return Some(BitmapGlyph {
            ppem: strike_ppem,
            format,
            data: body,
            x,
            y,
            width: 0,
            height: 0,
        });
    }
    None
}

/// The `CBDT` image for `glyph` from the strike best suited to `ppem`.
#[must_use]
pub fn cbdt_glyph<'a>(
    cblc: &[u8],
    cbdt: &'a [u8],
    glyph: u16,
    ppem: u16,
) -> Option<BitmapGlyph<'a>> {
    let sizes = u32_at(cblc, 4)?.min(256) as usize;
    let mut candidates: Vec<(u8, usize)> = Vec::new();
    for i in 0..sizes {
        let rec = 8 + i * 48;
        let start = u16_at(cblc, rec + 40)?;
        let end = u16_at(cblc, rec + 42)?;
        if glyph < start || glyph > end {
            continue;
        }
        candidates.push((*cblc.get(rec + 44)?, rec));
    }
    candidates.sort_unstable();
    let ppem_u8 = u8::try_from(ppem.min(255)).unwrap_or(255);
    let (strike_ppem, rec) = candidates
        .iter()
        .find(|(p, _)| *p >= ppem_u8)
        .or_else(|| candidates.last())
        .copied()?;
    let array = u32_at(cblc, rec)? as usize;
    let tables = u32_at(cblc, rec + 8)?.min(4096) as usize;
    for t in 0..tables {
        let at = array + t * 8;
        let first = u16_at(cblc, at)?;
        let last = u16_at(cblc, at + 2)?;
        if glyph < first || glyph > last {
            continue;
        }
        let sub = array + u32_at(cblc, at + 4)? as usize;
        let index_format = u16_at(cblc, sub)?;
        let image_format = u16_at(cblc, sub + 2)?;
        let image_base = u32_at(cblc, sub + 4)? as usize;
        let k = usize::from(glyph - first);
        let mut big_metrics: Option<&[u8]> = None;
        let (start, end) = match index_format {
            1 => (
                u32_at(cblc, sub + 8 + k * 4)? as usize,
                u32_at(cblc, sub + 12 + k * 4)? as usize,
            ),
            2 => {
                let size = u32_at(cblc, sub + 8)? as usize;
                big_metrics = crate::reader::slice(cblc, sub + 12, 8);
                (k * size, (k + 1) * size)
            }
            3 => (
                usize::from(u16_at(cblc, sub + 8 + k * 2)?),
                usize::from(u16_at(cblc, sub + 10 + k * 2)?),
            ),
            4 => {
                let n = u32_at(cblc, sub + 8)?.min(65_536) as usize;
                let mut found = None;
                for p in 0..n {
                    if u16_at(cblc, sub + 12 + p * 4)? == glyph {
                        found = Some((
                            usize::from(u16_at(cblc, sub + 14 + p * 4)?),
                            usize::from(u16_at(cblc, sub + 18 + p * 4)?),
                        ));
                        break;
                    }
                }
                found?
            }
            5 => {
                let size = u32_at(cblc, sub + 8)? as usize;
                big_metrics = crate::reader::slice(cblc, sub + 12, 8);
                let n = u32_at(cblc, sub + 20)?.min(65_536) as usize;
                let p = (0..n).find(|&p| u16_at(cblc, sub + 24 + p * 2) == Some(glyph))?;
                (p * size, (p + 1) * size)
            }
            _ => return None,
        };
        let data = cbdt.get(image_base + start..image_base + end)?;
        return decode_cbdt(data, image_format, big_metrics, u16::from(strike_ppem));
    }
    None
}

fn decode_cbdt<'a>(
    data: &'a [u8],
    format: u16,
    big: Option<&[u8]>,
    ppem: u16,
) -> Option<BitmapGlyph<'a>> {
    // (height, width, bearing x, bearing y) from small or big metrics.
    let (metrics, body): ((u8, u8, i8, i8), &[u8]) = match format {
        17 => {
            let m = (
                *data.first()?,
                *data.get(1)?,
                data.get(2)?.cast_signed(),
                data.get(3)?.cast_signed(),
            );
            let len = u32_at(data, 5)? as usize;
            (m, crate::reader::slice(data, 9, len)?)
        }
        18 => {
            let m = (
                *data.first()?,
                *data.get(1)?,
                data.get(2)?.cast_signed(),
                data.get(3)?.cast_signed(),
            );
            let len = u32_at(data, 8)? as usize;
            (m, crate::reader::slice(data, 12, len)?)
        }
        19 => {
            let b = big?;
            let m = (b[0], b[1], b[2].cast_signed(), b[3].cast_signed());
            let len = u32_at(data, 0)? as usize;
            (m, crate::reader::slice(data, 4, len)?)
        }
        _ => {
            let m = big.map_or((0, 0, 0, 0), |b| {
                (b[0], b[1], b[2].cast_signed(), b[3].cast_signed())
            });
            let tag = Tag::new(b"cbdt");
            return Some(BitmapGlyph {
                ppem,
                format: ImageFormat::Other(tag),
                data,
                x: i16::from(m.2),
                y: i16::from(m.3),
                width: u16::from(m.1),
                height: u16::from(m.0),
            });
        }
    };
    Some(BitmapGlyph {
        ppem,
        format: ImageFormat::Png,
        data: body,
        x: i16::from(metrics.2),
        y: i16::from(metrics.3),
        width: u16::from(metrics.1),
        height: u16::from(metrics.0),
    })
}
