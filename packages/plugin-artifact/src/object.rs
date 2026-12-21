//! Locating the record section in ELF, Mach-O (thin and universal) and PE files.
//!
//! Only the headers needed to find one named section are read, every offset
//! is bounds-checked, and nothing is mapped or executed.

use crate::{ELF_SECTION, Error, MACHO_SECTION, MACHO_SEGMENT, PE_SECTION};

/// Bytes of every record section in `file` (several for a universal binary).
///
/// # Errors
/// [`Error::Malformed`] when `file` is not a well-formed ELF, Mach-O or PE file.
pub fn record_sections(file: &[u8]) -> Result<Vec<&[u8]>, Error> {
    match file.get(..4) {
        Some([0x7f, b'E', b'L', b'F']) => Ok(elf_section(file, ELF_SECTION)?.into_iter().collect()),
        Some([0xca, 0xfe, 0xba, 0xbe | 0xbf]) => universal_sections(file),
        Some([0xfe, 0xed, 0xfa, 0xce | 0xcf] | [0xce | 0xcf, 0xfa, 0xed, 0xfe]) => {
            Ok(macho_section(file)?.into_iter().collect())
        }
        Some([b'M', b'Z', ..]) => Ok(pe_section(file, PE_SECTION)?.into_iter().collect()),
        _ => Err(malformed("not an ELF, Mach-O or PE file")),
    }
}

fn malformed(reason: &str) -> Error {
    Error::Malformed(reason.to_owned())
}

#[derive(Clone, Copy)]
struct Reader<'a> {
    bytes: &'a [u8],
    big_endian: bool,
}

impl<'a> Reader<'a> {
    fn get<const N: usize>(self, at: u64) -> Result<[u8; N], Error> {
        let start = usize::try_from(at).map_err(|_| malformed("offset out of range"))?;
        let bytes = start
            .checked_add(N)
            .and_then(|end| self.bytes.get(start..end))
            .ok_or_else(|| malformed("structure extends past the end of the file"))?;
        let mut out = [0u8; N];
        out.copy_from_slice(bytes);
        if self.big_endian {
            out.reverse();
        }
        Ok(out)
    }
    fn u16(self, at: u64) -> Result<u16, Error> {
        self.get(at).map(u16::from_le_bytes)
    }
    fn u32(self, at: u64) -> Result<u32, Error> {
        self.get(at).map(u32::from_le_bytes)
    }
    fn u64(self, at: u64) -> Result<u64, Error> {
        self.get(at).map(u64::from_le_bytes)
    }
    fn slice(self, at: u64, len: u64) -> Result<&'a [u8], Error> {
        let start = usize::try_from(at).map_err(|_| malformed("offset out of range"))?;
        let len = usize::try_from(len).map_err(|_| malformed("size out of range"))?;
        start
            .checked_add(len)
            .and_then(|end| self.bytes.get(start..end))
            .ok_or_else(|| malformed("section data extends past the end of the file"))
    }
    /// A fixed-size name field, without its NUL padding.
    fn name(self, at: u64, len: u64) -> Result<&'a [u8], Error> {
        let field = self.slice(at, len)?;
        Ok(field
            .iter()
            .position(|byte| *byte == 0)
            .map_or(field, |end| &field[..end]))
    }
}

const SHT_NOBITS: u32 = 8;

fn elf_section<'a>(file: &'a [u8], wanted: &str) -> Result<Option<&'a [u8]>, Error> {
    let wide = match file.get(4) {
        Some(1) => false,
        Some(2) => true,
        _ => return Err(malformed("unknown ELF class")),
    };
    let big_endian = match file.get(5) {
        Some(1) => false,
        Some(2) => true,
        _ => return Err(malformed("unknown ELF byte order")),
    };
    let reader = Reader {
        bytes: file,
        big_endian,
    };
    let (shoff, shentsize, mut shnum, mut shstrndx) = if wide {
        (
            reader.u64(0x28)?,
            u64::from(reader.u16(0x3a)?),
            u64::from(reader.u16(0x3c)?),
            u32::from(reader.u16(0x3e)?),
        )
    } else {
        (
            u64::from(reader.u32(0x20)?),
            u64::from(reader.u16(0x2e)?),
            u64::from(reader.u16(0x30)?),
            u32::from(reader.u16(0x32)?),
        )
    };
    if shoff == 0 {
        return Ok(None);
    }
    let minimum = if wide { 64 } else { 40 };
    if shentsize < minimum {
        return Err(malformed("ELF section headers are too small"));
    }
    // Header fields that overflow live in section header 0.
    let header = |index: u64| -> Result<u64, Error> {
        index
            .checked_mul(shentsize)
            .and_then(|offset| offset.checked_add(shoff))
            .ok_or_else(|| malformed("section header offset overflows"))
    };
    if shnum == 0 {
        let first = header(0)?;
        shnum = if wide {
            reader.u64(first + 32)?
        } else {
            u64::from(reader.u32(first + 20)?)
        };
    }
    if shstrndx == 0xffff {
        shstrndx = reader.u32(header(0)? + if wide { 40 } else { 24 })?;
    }
    if shnum > (file.len() as u64) / shentsize {
        return Err(malformed("more ELF section headers than fit in the file"));
    }
    let section = |index: u64| -> Result<(u32, u32, u64, u64), Error> {
        let at = header(index)?;
        let name = reader.u32(at)?;
        let kind = reader.u32(at + 4)?;
        let (offset, size) = if wide {
            (reader.u64(at + 24)?, reader.u64(at + 32)?)
        } else {
            (
                u64::from(reader.u32(at + 16)?),
                u64::from(reader.u32(at + 20)?),
            )
        };
        Ok((name, kind, offset, size))
    };
    if u64::from(shstrndx) >= shnum {
        return Err(malformed("ELF section name table index out of range"));
    }
    let (_, _, names_offset, names_size) = section(u64::from(shstrndx))?;
    let names = reader.slice(names_offset, names_size)?;
    let mut found = None;
    for index in 0..shnum {
        let (name, kind, offset, size) = section(index)?;
        let name = names
            .get(name as usize..)
            .map(|rest| {
                rest.iter()
                    .position(|byte| *byte == 0)
                    .map_or(rest, |end| &rest[..end])
            })
            .ok_or_else(|| malformed("ELF section name out of range"))?;
        if name != wanted.as_bytes() {
            continue;
        }
        if kind == SHT_NOBITS {
            return Err(Error::InvalidRecord(
                "the record section has no file data".into(),
            ));
        }
        if found.is_some() {
            return Err(Error::InvalidRecord("more than one record section".into()));
        }
        found = Some(reader.slice(offset, size)?);
    }
    Ok(found)
}

const LC_SEGMENT: u32 = 0x1;
const LC_SEGMENT_64: u32 = 0x19;
const S_ZEROFILL: u32 = 0x1;
const S_GB_ZEROFILL: u32 = 0xc;
const S_THREAD_LOCAL_ZEROFILL: u32 = 0x12;

fn macho_section(file: &[u8]) -> Result<Option<&[u8]>, Error> {
    let (wide, big_endian) = match file.get(..4) {
        Some([0xcf, 0xfa, 0xed, 0xfe]) => (true, false),
        Some([0xce, 0xfa, 0xed, 0xfe]) => (false, false),
        Some([0xfe, 0xed, 0xfa, 0xcf]) => (true, true),
        Some([0xfe, 0xed, 0xfa, 0xce]) => (false, true),
        _ => return Err(malformed("not a Mach-O file")),
    };
    let reader = Reader {
        bytes: file,
        big_endian,
    };
    let ncmds = reader.u32(16)?;
    let sizeofcmds = u64::from(reader.u32(20)?);
    let header_len: u64 = if wide { 32 } else { 28 };
    let end = header_len + sizeofcmds;
    if end > file.len() as u64 {
        return Err(malformed(
            "Mach-O load commands extend past the end of the file",
        ));
    }
    let mut at = header_len;
    let mut found = None;
    for _ in 0..ncmds {
        let cmd = reader.u32(at)?;
        let cmdsize = u64::from(reader.u32(at + 4)?);
        if cmdsize < 8 || at + cmdsize > end {
            return Err(malformed("Mach-O load command size out of range"));
        }
        if cmd == LC_SEGMENT_64 || cmd == LC_SEGMENT {
            let segment_wide = cmd == LC_SEGMENT_64;
            let (nsects_at, sections_at, section_len) = if segment_wide {
                (64, 72, 80)
            } else {
                (48, 56, 68)
            };
            let nsects = u64::from(reader.u32(at + nsects_at)?);
            if sections_at + nsects * section_len > cmdsize {
                return Err(malformed(
                    "Mach-O sections extend past their segment command",
                ));
            }
            for index in 0..nsects {
                let section = at + sections_at + index * section_len;
                if reader.name(section, 16)? != MACHO_SECTION.as_bytes()
                    || reader.name(section + 16, 16)? != MACHO_SEGMENT.as_bytes()
                {
                    continue;
                }
                let (size, offset, flags) = if segment_wide {
                    (
                        reader.u64(section + 40)?,
                        reader.u32(section + 48)?,
                        reader.u32(section + 64)?,
                    )
                } else {
                    (
                        u64::from(reader.u32(section + 36)?),
                        reader.u32(section + 40)?,
                        reader.u32(section + 56)?,
                    )
                };
                if matches!(
                    flags & 0xff,
                    S_ZEROFILL | S_GB_ZEROFILL | S_THREAD_LOCAL_ZEROFILL
                ) {
                    return Err(Error::InvalidRecord(
                        "the record section has no file data".into(),
                    ));
                }
                if found.is_some() {
                    return Err(Error::InvalidRecord("more than one record section".into()));
                }
                found = Some(reader.slice(u64::from(offset), size)?);
            }
        }
        at += cmdsize;
    }
    Ok(found)
}

/// Fat binaries never hold more architectures than this; Java class files
/// share the `cafebabe` magic and have a large version number there instead.
const MAX_FAT_ARCHES: u32 = 64;

fn universal_sections(file: &[u8]) -> Result<Vec<&[u8]>, Error> {
    let wide = file.get(3) == Some(&0xbf);
    let reader = Reader {
        bytes: file,
        big_endian: true,
    };
    let count = reader.u32(4)?;
    if count == 0 || count > MAX_FAT_ARCHES {
        return Err(malformed("not a universal Mach-O binary"));
    }
    let mut sections = Vec::new();
    for index in 0..u64::from(count) {
        let (offset, size) = if wide {
            let entry = 8 + index * 32;
            (reader.u64(entry + 8)?, reader.u64(entry + 16)?)
        } else {
            let entry = 8 + index * 20;
            (
                u64::from(reader.u32(entry + 8)?),
                u64::from(reader.u32(entry + 12)?),
            )
        };
        let slice = reader.slice(offset, size)?;
        if let Some(section) = macho_section(slice)? {
            sections.push(section);
        }
    }
    Ok(sections)
}

fn pe_section<'a>(file: &'a [u8], wanted: &str) -> Result<Option<&'a [u8]>, Error> {
    let reader = Reader {
        bytes: file,
        big_endian: false,
    };
    let pe = u64::from(reader.u32(0x3c)?);
    if reader.get::<4>(pe)? != *b"PE\0\0" {
        return Err(malformed("missing PE signature"));
    }
    let coff = pe + 4;
    let sections = u64::from(reader.u16(coff + 2)?);
    let optional = u64::from(reader.u16(coff + 16)?);
    let table = coff + 20 + optional;
    let mut found = None;
    for index in 0..sections {
        let at = table + index * 40;
        if reader.name(at, 8)? != wanted.as_bytes() {
            continue;
        }
        let virtual_size = u64::from(reader.u32(at + 8)?);
        let raw_size = u64::from(reader.u32(at + 16)?);
        let raw = u64::from(reader.u32(at + 20)?);
        // Raw data is padded to the file alignment; the virtual size is exact.
        let size = if virtual_size == 0 {
            raw_size
        } else {
            virtual_size.min(raw_size)
        };
        if found.is_some() {
            return Err(Error::InvalidRecord("more than one record section".into()));
        }
        found = Some(reader.slice(raw, size)?);
    }
    Ok(found)
}

#[cfg(test)]
// Synthetic files are a few hundred bytes; their offsets always fit.
#[allow(clippy::cast_possible_truncation)]
mod tests {
    use super::*;
    use crate::{Record, encode_record, read_record, record_len};

    const METADATA: &[u8] = br#"{"plugin_id":"example"}"#;
    const RECORD_LEN: usize = record_len(METADATA);

    fn record() -> Vec<u8> {
        let bytes: [u8; RECORD_LEN] = encode_record(3, 32767, METADATA);
        bytes.to_vec()
    }

    fn expected() -> Record {
        Record {
            abi_version: 3,
            capabilities: 32767,
            metadata: METADATA.to_vec(),
        }
    }

    fn put(file: &mut [u8], at: usize, bytes: &[u8]) {
        file[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// A minimal 64-bit little-endian ELF: null section, the record section,
    /// a decoy and the name table.
    fn elf64(section_name: &str) -> Vec<u8> {
        let names = format!("\0{section_name}\0.text\0.shstrtab\0");
        let record = record();
        let data = 64;
        let names_at = data + record.len();
        let shoff = (names_at + names.len()).next_multiple_of(8);
        let mut file = vec![0u8; shoff + 4 * 64];
        put(&mut file, 0, &[0x7f, b'E', b'L', b'F', 2, 1, 1]);
        put(&mut file, 0x28, &(shoff as u64).to_le_bytes());
        put(&mut file, 0x3a, &64u16.to_le_bytes());
        put(&mut file, 0x3c, &4u16.to_le_bytes());
        put(&mut file, 0x3e, &3u16.to_le_bytes());
        put(&mut file, data, &record);
        put(&mut file, names_at, names.as_bytes());
        let header =
            |file: &mut Vec<u8>, index: usize, name: u32, kind: u32, offset: usize, size: usize| {
                let at = shoff + index * 64;
                put(file, at, &name.to_le_bytes());
                put(file, at + 4, &kind.to_le_bytes());
                put(file, at + 24, &(offset as u64).to_le_bytes());
                put(file, at + 32, &(size as u64).to_le_bytes());
            };
        let text = 2 + section_name.len() as u32;
        header(&mut file, 1, 1, 1, data, record.len());
        header(&mut file, 2, text, 1, data, 4);
        header(&mut file, 3, text + 6, 3, names_at, names.len());
        file
    }

    /// A minimal 32-bit big-endian ELF with only the record section.
    fn elf32_big_endian() -> Vec<u8> {
        let names = b"\0.bmux_plugin\0.shstrtab\0";
        let record = record();
        let data = 52;
        let names_at = data + record.len();
        let shoff = (names_at + names.len()).next_multiple_of(4);
        let mut file = vec![0u8; shoff + 3 * 40];
        put(&mut file, 0, &[0x7f, b'E', b'L', b'F', 1, 2, 1]);
        put(&mut file, 0x20, &(shoff as u32).to_be_bytes());
        put(&mut file, 0x2e, &40u16.to_be_bytes());
        put(&mut file, 0x30, &3u16.to_be_bytes());
        put(&mut file, 0x32, &2u16.to_be_bytes());
        put(&mut file, data, &record);
        put(&mut file, names_at, names);
        for (index, name, offset, size) in [
            (1usize, 1u32, data, record.len()),
            (2, 14, names_at, names.len()),
        ] {
            let at = shoff + index * 40;
            put(&mut file, at, &name.to_be_bytes());
            put(&mut file, at + 4, &1u32.to_be_bytes());
            put(&mut file, at + 16, &(offset as u32).to_be_bytes());
            put(&mut file, at + 20, &(size as u32).to_be_bytes());
        }
        file
    }

    fn name16(name: &str) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[..name.len()].copy_from_slice(name.as_bytes());
        out
    }

    /// A minimal 64-bit Mach-O with one `__DATA` segment of two sections.
    fn macho64(section: &str) -> Vec<u8> {
        let record = record();
        let cmdsize = 72 + 2 * 80;
        let data = 32 + cmdsize;
        let mut file = vec![0u8; data + record.len()];
        put(&mut file, 0, &[0xcf, 0xfa, 0xed, 0xfe]);
        put(&mut file, 16, &1u32.to_le_bytes());
        put(&mut file, 20, &(cmdsize as u32).to_le_bytes());
        let command = 32;
        put(&mut file, command, &LC_SEGMENT_64.to_le_bytes());
        put(&mut file, command + 4, &(cmdsize as u32).to_le_bytes());
        put(&mut file, command + 8, &name16("__DATA"));
        put(&mut file, command + 64, &2u32.to_le_bytes());
        for (index, name) in [(0usize, "__data"), (1, section)] {
            let at = command + 72 + index * 80;
            put(&mut file, at, &name16(name));
            put(&mut file, at + 16, &name16("__DATA"));
            put(&mut file, at + 40, &(record.len() as u64).to_le_bytes());
            put(&mut file, at + 48, &(data as u32).to_le_bytes());
        }
        put(&mut file, data, &record);
        file
    }

    fn universal(slices: &[Vec<u8>]) -> Vec<u8> {
        let mut file = vec![0u8; 8 + 20 * slices.len()];
        put(&mut file, 0, &[0xca, 0xfe, 0xba, 0xbe]);
        put(&mut file, 4, &(slices.len() as u32).to_be_bytes());
        for (index, slice) in slices.iter().enumerate() {
            let offset = file.len().next_multiple_of(16);
            file.resize(offset, 0);
            let entry = 8 + index * 20;
            put(&mut file, entry + 8, &(offset as u32).to_be_bytes());
            put(&mut file, entry + 12, &(slice.len() as u32).to_be_bytes());
            file.extend_from_slice(slice);
        }
        file
    }

    /// A minimal PE32+ image with a `.text` and the record section, whose raw
    /// data is padded to the file alignment.
    fn pe(section: &str) -> Vec<u8> {
        let record = record();
        let pe: usize = 0x80;
        let optional = 240;
        let table = pe + 24 + optional;
        let data = (table + 2 * 40).next_multiple_of(0x200);
        let raw_size = record.len().next_multiple_of(0x200);
        let mut file = vec![0u8; data + raw_size];
        put(&mut file, 0, b"MZ");
        put(&mut file, 0x3c, &(pe as u32).to_le_bytes());
        put(&mut file, pe, b"PE\0\0");
        put(&mut file, pe + 6, &2u16.to_le_bytes());
        put(&mut file, pe + 20, &(optional as u16).to_le_bytes());
        put(&mut file, table, b".text\0\0\0");
        let mut name = [0u8; 8];
        name[..section.len()].copy_from_slice(section.as_bytes());
        let at = table + 40;
        put(&mut file, at, &name);
        put(&mut file, at + 8, &(record.len() as u32).to_le_bytes());
        put(&mut file, at + 16, &(raw_size as u32).to_le_bytes());
        put(&mut file, at + 20, &(data as u32).to_le_bytes());
        put(&mut file, data, &record);
        file
    }

    #[test]
    fn finds_the_record_in_every_format() {
        for file in [
            elf64(ELF_SECTION),
            elf32_big_endian(),
            macho64(MACHO_SECTION),
            universal(&[macho64(MACHO_SECTION), macho64(MACHO_SECTION)]),
            pe(PE_SECTION),
        ] {
            assert_eq!(read_record(&file).unwrap(), expected());
        }
    }

    #[test]
    fn a_file_without_the_section_has_no_record() {
        for file in [
            elf64(".bmux_other"),
            macho64("__other"),
            universal(&[macho64("__other")]),
            pe(".other"),
        ] {
            assert_eq!(read_record(&file), Err(Error::Missing));
        }
    }

    #[test]
    fn slices_with_different_records_are_rejected() {
        let mut other = macho64(MACHO_SECTION);
        let last = other.len() - 1;
        other[last] = b'!';
        assert!(matches!(
            read_record(&universal(&[macho64(MACHO_SECTION), other])),
            Err(Error::InvalidRecord(_))
        ));
    }

    #[test]
    fn unknown_files_are_malformed() {
        assert!(matches!(
            read_record(b"#!/bin/sh\n"),
            Err(Error::Malformed(_))
        ));
        assert!(matches!(read_record(b""), Err(Error::Malformed(_))));
        // A Java class file shares the universal magic.
        assert!(matches!(
            read_record(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 0x41]),
            Err(Error::Malformed(_))
        ));
    }

    /// Every truncation and every single-byte corruption of a valid file
    /// either reads a record or fails cleanly; none panics.
    #[test]
    fn damaged_files_never_panic() {
        for file in [
            elf64(ELF_SECTION),
            elf32_big_endian(),
            macho64(MACHO_SECTION),
            universal(&[macho64(MACHO_SECTION)]),
            pe(PE_SECTION),
        ] {
            for end in 0..file.len() {
                let _ = read_record(&file[..end]);
            }
            for index in 0..file.len() {
                for value in [0x00, 0xff, 0x7f, 0x80] {
                    let mut damaged = file.clone();
                    damaged[index] = value;
                    let _ = read_record(&damaged);
                }
            }
        }
    }
}
