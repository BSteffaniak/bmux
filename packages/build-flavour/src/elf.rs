//! Just enough of little-endian ELF64 to check a build: section sizes by name, a section's
//! bytes, and function symbol addresses.

use std::collections::BTreeMap;

/// A section header: address, file offset and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Section {
    /// Virtual address.
    pub address: u64,
    /// Offset in the file.
    pub offset: u64,
    /// Size in bytes.
    pub size: u64,
    /// `sh_type`.
    pub kind: u32,
    /// `sh_link`.
    pub link: u32,
    /// `sh_entsize`.
    pub entry_size: u64,
}

/// A parsed little-endian ELF64 file's sections.
pub struct Elf<'a> {
    bytes: &'a [u8],
    sections: Vec<(String, Section)>,
}

fn u16_at(bytes: &[u8], at: u64) -> Option<u64> {
    let at = usize::try_from(at).ok()?;
    Some(u64::from(u16::from_le_bytes(
        bytes.get(at..at + 2)?.try_into().ok()?,
    )))
}

fn u32_at(bytes: &[u8], at: u64) -> Option<u64> {
    let at = usize::try_from(at).ok()?;
    Some(u64::from(u32::from_le_bytes(
        bytes.get(at..at + 4)?.try_into().ok()?,
    )))
}

fn u64_at(bytes: &[u8], at: u64) -> Option<u64> {
    let at = usize::try_from(at).ok()?;
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn c_string(bytes: &[u8], at: u64) -> Option<&str> {
    let tail = bytes.get(usize::try_from(at).ok()?..)?;
    let end = tail.iter().position(|&b| b == 0)?;
    std::str::from_utf8(&tail[..end]).ok()
}

impl<'a> Elf<'a> {
    /// Parses `bytes`; `None` when they are not a little-endian ELF64 file.
    #[must_use]
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.get(0..4)? != b"\x7fELF" || *bytes.get(4)? != 2 || *bytes.get(5)? != 1 {
            return None;
        }
        let shoff = u64_at(bytes, 0x28)?;
        let shentsize = u16_at(bytes, 0x3a)?;
        let shnum = u16_at(bytes, 0x3c)?;
        let shstrndx = u16_at(bytes, 0x3e)?;
        let header = |i: u64| -> Option<(u64, Section)> {
            let sh = shoff + i * shentsize;
            Some((
                u32_at(bytes, sh)?,
                Section {
                    kind: u32::try_from(u32_at(bytes, sh + 4)?).ok()?,
                    address: u64_at(bytes, sh + 0x10)?,
                    offset: u64_at(bytes, sh + 0x18)?,
                    size: u64_at(bytes, sh + 0x20)?,
                    link: u32::try_from(u32_at(bytes, sh + 0x28)?).ok()?,
                    entry_size: u64_at(bytes, sh + 0x38)?,
                },
            ))
        };
        let names = header(shstrndx)?.1;
        let mut sections = Vec::new();
        for i in 0..shnum {
            let (name, section) = header(i)?;
            let name = c_string(bytes, names.offset + name)?.to_string();
            sections.push((name, section));
        }
        Some(Self { bytes, sections })
    }

    /// The first section called `name`.
    #[must_use]
    pub fn section(&self, name: &str) -> Option<Section> {
        self.sections
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, s)| *s)
    }

    /// The bytes of the section called `name` (empty for `NOBITS` or a missing one).
    #[must_use]
    pub fn section_bytes(&self, name: &str) -> &'a [u8] {
        self.section(name)
            .filter(|s| s.kind != 8)
            .and_then(|s| {
                let start = usize::try_from(s.offset).ok()?;
                let end = start.checked_add(usize::try_from(s.size).ok()?)?;
                self.bytes.get(start..end)
            })
            .unwrap_or_default()
    }

    /// Whether lld linked the file (its `.comment` names it).
    #[must_use]
    pub fn linked_by_lld(&self) -> bool {
        let comment = self.section_bytes(".comment");
        comment.windows(3).any(|w| w == b"LLD")
    }

    /// Function symbols (`.symtab`, none when stripped): mangled name to address.
    #[must_use]
    pub fn functions(&self) -> BTreeMap<&'a str, u64> {
        self.function_symbols()
            .into_iter()
            .map(|(address, _, name)| (name, address))
            .collect()
    }

    /// The lowest loadable segment's address minus its file offset (0 for a
    /// position-independent executable): subtracted from symbol addresses, it gives the
    /// addresses callgrind reports.
    #[must_use]
    pub fn load_bias(&self) -> u64 {
        let bytes = self.bytes;
        let run = || -> Option<u64> {
            let (phoff, phentsize, phnum) = (
                u64_at(bytes, 0x20)?,
                u16_at(bytes, 0x36)?,
                u16_at(bytes, 0x38)?,
            );
            let mut bias: Option<u64> = None;
            for i in 0..phnum {
                let ph = phoff + i * phentsize;
                if u32_at(bytes, ph)? == 1 {
                    let lowest = u64_at(bytes, ph + 0x10)?.checked_sub(u64_at(bytes, ph + 8)?)?;
                    bias = Some(bias.map_or(lowest, |b| b.min(lowest)));
                }
            }
            bias
        };
        run().unwrap_or(0)
    }

    /// Function symbols as `(address, size, mangled name)`, by address.
    #[must_use]
    pub fn function_symbols(&self) -> Vec<(u64, u64, &'a str)> {
        let mut out = Vec::new();
        let Some(symtab) = self.section(".symtab") else {
            return out;
        };
        let Some(strtab) = self.sections.get(symtab.link as usize).map(|(_, s)| *s) else {
            return out;
        };
        let bytes = self.bytes;
        let step = usize::try_from(symtab.entry_size.max(1)).unwrap_or(24);
        for s in (symtab.offset..symtab.offset + symtab.size).step_by(step) {
            let (Some(name), Some(info), Some(value), Some(size)) = (
                u32_at(bytes, s),
                bytes.get(usize::try_from(s + 4).unwrap_or(usize::MAX)),
                u64_at(bytes, s + 8),
                u64_at(bytes, s + 16),
            ) else {
                break;
            };
            if info & 0xf != 2 || value == 0 || size == 0 {
                continue;
            }
            if let Some(name) = c_string(bytes, strtab.offset + name) {
                out.push((value, size, name));
            }
        }
        out.sort_unstable();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Elf;

    #[test]
    fn rejects_what_is_not_elf64() {
        assert!(Elf::parse(b"#!/bin/sh\n").is_none());
        assert!(Elf::parse(b"").is_none());
    }

    #[test]
    fn reads_its_own_test_binary() {
        let exe = std::env::current_exe().unwrap();
        let bytes = std::fs::read(exe).unwrap();
        if let Some(elf) = Elf::parse(&bytes) {
            assert!(elf.section(".text").is_some_and(|s| s.size > 0));
        }
    }
}
