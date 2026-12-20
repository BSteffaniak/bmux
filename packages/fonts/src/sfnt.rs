//! The SFNT container: single fonts, TrueType collections (`ttcf`) and the table directory.

use crate::reader::{Reader, Tag, u32_at};

/// Why font data could not be opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontError {
    /// The data is not an SFNT, collection, WOFF or WOFF2 font.
    UnknownFormat,
    /// A collection index past the last face.
    FaceIndexOutOfRange,
    /// A required structure is truncated or inconsistent.
    Malformed(&'static str),
    /// A required table is missing.
    MissingTable(Tag),
    /// Decompressed data would exceed the size limit.
    LimitExceeded,
    /// The format needs a feature that is not compiled in (`woff`, `woff2`).
    Unsupported(&'static str),
}

impl std::fmt::Display for FontError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownFormat => f.write_str("not a recognised font format"),
            Self::FaceIndexOutOfRange => f.write_str("face index out of range"),
            Self::Malformed(why) => write!(f, "malformed font: {why}"),
            Self::MissingTable(tag) => write!(f, "missing required table '{tag}'"),
            Self::LimitExceeded => f.write_str("font data exceeds the size limit"),
            Self::Unsupported(what) => write!(f, "unsupported font format: {what}"),
        }
    }
}

impl std::error::Error for FontError {}

/// The container format of font data, from its first four bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// TrueType outlines (`0x00010000` or `true`).
    TrueType,
    /// CFF outlines (`OTTO`).
    OpenTypeCff,
    /// A TrueType collection (`ttcf`).
    Collection,
    /// WOFF 1.0 (`wOFF`).
    Woff,
    /// WOFF 2.0 (`wOF2`).
    Woff2,
}

/// Identify the container of `data`.
#[must_use]
pub fn container(data: &[u8]) -> Option<Container> {
    match data.get(0..4)? {
        [0, 1, 0, 0] | b"true" | b"typ1" => Some(Container::TrueType),
        b"OTTO" => Some(Container::OpenTypeCff),
        b"ttcf" => Some(Container::Collection),
        b"wOFF" => Some(Container::Woff),
        b"wOF2" => Some(Container::Woff2),
        _ => None,
    }
}

/// The number of faces in SFNT or collection data (1 for a single font, 0 if unknown).
#[must_use]
pub fn face_count(data: &[u8]) -> u32 {
    match container(data) {
        Some(Container::Collection) => u32_at(data, 8).unwrap_or(0).min(65_536),
        Some(Container::TrueType | Container::OpenTypeCff) => 1,
        _ => 0,
    }
}

/// One table directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableRecord {
    /// Table tag.
    pub tag: Tag,
    /// Checksum as stored.
    pub checksum: u32,
    /// Offset from the start of the file.
    pub offset: u32,
    /// Length in bytes.
    pub length: u32,
}

/// A face inside SFNT data: the whole file plus the offset of its table directory.
///
/// Table offsets in a collection are relative to the whole file, so the full data is kept.
#[derive(Debug, Clone, Copy)]
pub struct FontRef<'a> {
    data: &'a [u8],
    offset: u32,
    num_tables: u16,
}

impl<'a> FontRef<'a> {
    /// Open face `index` of SFNT or collection data.
    ///
    /// # Errors
    ///
    /// Returns [`FontError::UnknownFormat`] for non-SFNT data (decode WOFF and WOFF2 first
    /// with [`crate::woff::decode`] / [`crate::woff2::decode`]),
    /// [`FontError::FaceIndexOutOfRange`] for a bad collection index, and
    /// [`FontError::Malformed`] when the directory is truncated.
    pub fn new(data: &'a [u8], index: u32) -> Result<Self, FontError> {
        let offset = match container(data) {
            Some(Container::Collection) => {
                let count = face_count(data);
                if index >= count {
                    return Err(FontError::FaceIndexOutOfRange);
                }
                u32_at(data, 12 + 4 * index as usize)
                    .ok_or(FontError::Malformed("collection header"))?
            }
            Some(Container::TrueType | Container::OpenTypeCff) => {
                if index != 0 {
                    return Err(FontError::FaceIndexOutOfRange);
                }
                0
            }
            Some(Container::Woff | Container::Woff2) => {
                return Err(FontError::Unsupported("decode WOFF/WOFF2 before opening"));
            }
            None => return Err(FontError::UnknownFormat),
        };
        let mut r = Reader::at(data, offset as usize);
        let version = r.bytes(4).ok_or(FontError::Malformed("offset table"))?;
        if !matches!(version, [0, 1, 0, 0] | b"true" | b"typ1" | b"OTTO") {
            return Err(FontError::Malformed("offset table version"));
        }
        let num_tables = r.u16().ok_or(FontError::Malformed("offset table"))?;
        let dir_end = offset as usize + 12 + usize::from(num_tables) * 16;
        if dir_end > data.len() {
            return Err(FontError::Malformed("table directory is truncated"));
        }
        Ok(Self {
            data,
            offset,
            num_tables,
        })
    }

    /// The whole file.
    #[must_use]
    pub const fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Offset of this face's table directory within [`Self::data`].
    #[must_use]
    pub const fn offset(&self) -> u32 {
        self.offset
    }

    /// The table directory entries.
    pub fn records(&self) -> impl Iterator<Item = TableRecord> + 'a {
        let data = self.data;
        let base = self.offset as usize + 12;
        (0..usize::from(self.num_tables)).filter_map(move |i| {
            let mut r = Reader::at(data, base + i * 16);
            Some(TableRecord {
                tag: r.tag()?,
                checksum: r.u32()?,
                offset: r.u32()?,
                length: r.u32()?,
            })
        })
    }

    /// The bytes of table `tag`, if present and in range.
    #[must_use]
    pub fn table(&self, tag: Tag) -> Option<&'a [u8]> {
        let record = self.records().find(|r| r.tag == tag)?;
        let start = record.offset as usize;
        self.data
            .get(start..start.checked_add(record.length as usize)?)
    }

    /// Whether table `tag` is present.
    #[must_use]
    pub fn has_table(&self, tag: Tag) -> bool {
        self.records().any(|r| r.tag == tag)
    }
}

/// Assemble an SFNT from tables (used by the WOFF decoders and tests). Tables are written
/// in tag order with 4-byte alignment and correct directory checksums.
#[must_use]
pub fn build_sfnt(flavor: u32, tables: &[(Tag, Vec<u8>)]) -> Vec<u8> {
    let mut tables: Vec<&(Tag, Vec<u8>)> = tables.iter().collect();
    tables.sort_by_key(|(tag, _)| *tag);
    let count = u16::try_from(tables.len()).unwrap_or(u16::MAX);
    let mut search = 1u16;
    let mut selector = 0u16;
    while search.saturating_mul(2) <= count {
        search *= 2;
        selector += 1;
    }
    let search_range = search.saturating_mul(16);
    let mut out = Vec::new();
    out.extend_from_slice(&flavor.to_be_bytes());
    out.extend_from_slice(&count.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&selector.to_be_bytes());
    out.extend_from_slice(
        &count
            .saturating_mul(16)
            .saturating_sub(search_range)
            .to_be_bytes(),
    );
    let mut offset = 12 + tables.len() * 16;
    for (tag, bytes) in &tables {
        out.extend_from_slice(&tag.0);
        out.extend_from_slice(&checksum(bytes).to_be_bytes());
        out.extend_from_slice(&u32::try_from(offset).unwrap_or(u32::MAX).to_be_bytes());
        out.extend_from_slice(&u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_be_bytes());
        offset += bytes.len().next_multiple_of(4);
    }
    for (_, bytes) in &tables {
        out.extend_from_slice(bytes);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

/// The OpenType table checksum.
#[must_use]
pub fn checksum(bytes: &[u8]) -> u32 {
    let mut sum = 0u32;
    for chunk in bytes.chunks(4) {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(word));
    }
    sum
}
