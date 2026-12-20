//! WOFF 1.0 decoding: zlib-compressed tables (via `switchy_deflate`) reassembled into SFNT.

use crate::reader::{Reader, Tag};
use crate::sfnt::{FontError, build_sfnt};

/// Decode WOFF `data` into SFNT bytes, refusing output larger than `limit`.
///
/// # Errors
///
/// Returns [`FontError::UnknownFormat`] for non-WOFF data, [`FontError::Malformed`] for
/// inconsistent headers, table ranges or compressed data, and
/// [`FontError::LimitExceeded`] when the font would exceed `limit` bytes.
pub fn decode(data: &[u8], limit: usize) -> Result<Vec<u8>, FontError> {
    let mut r = Reader::new(data);
    if r.tag() != Some(Tag::new(b"wOFF")) {
        return Err(FontError::UnknownFormat);
    }
    let bad = FontError::Malformed("WOFF header");
    let flavor = r.u32().ok_or(bad)?;
    let _length = r.u32().ok_or(bad)?;
    let num_tables = r.u16().ok_or(bad)?;
    r.skip(2);
    let total = r.u32().ok_or(bad)? as usize;
    if total > limit {
        return Err(FontError::LimitExceeded);
    }
    let mut tables = Vec::with_capacity(usize::from(num_tables));
    let mut budget = limit;
    for i in 0..usize::from(num_tables) {
        let mut e = Reader::at(data, 44 + i * 20);
        let bad = FontError::Malformed("WOFF table directory");
        let tag = e.tag().ok_or(bad)?;
        let offset = e.u32().ok_or(bad)? as usize;
        let comp = e.u32().ok_or(bad)? as usize;
        let orig = e.u32().ok_or(bad)? as usize;
        if orig > budget {
            return Err(FontError::LimitExceeded);
        }
        budget -= orig;
        let stored = crate::reader::slice(data, offset, comp)
            .ok_or(FontError::Malformed("WOFF table out of range"))?;
        let bytes = match comp.cmp(&orig) {
            std::cmp::Ordering::Less => {
                let out = switchy_deflate::decompress(switchy_deflate::Format::Zlib, stored, orig)
                    .map_err(|_| FontError::Malformed("WOFF table does not inflate"))?;
                if out.len() != orig {
                    return Err(FontError::Malformed(
                        "WOFF table inflates to the wrong length",
                    ));
                }
                out
            }
            std::cmp::Ordering::Equal => stored.to_vec(),
            std::cmp::Ordering::Greater => {
                return Err(FontError::Malformed(
                    "WOFF compressed length exceeds the original",
                ));
            }
        };
        tables.push((tag, bytes));
    }
    Ok(build_sfnt(flavor, &tables))
}
