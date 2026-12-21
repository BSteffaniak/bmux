#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The metadata record a packaged bmux plugin carries in its own file.
//!
//! A plugin's metadata (identity, roles, capabilities and the generated
//! manifest the packager publishes as `plugin.toml`) is produced by plugin
//! code at run time. The packager evaluates it once, at build time, and the
//! SDK's packaged entry compiles it into a dedicated object-file section:
//!
//! | format | section |
//! | --- | --- |
//! | ELF | `.bmux_plugin` |
//! | Mach-O | `__DATA,__bmux_plugin` |
//! | PE / COFF | `.bmuxplg` |
//!
//! Everything after the build (install, discovery, `--declaration-of`) reads
//! the record from the file with [`read_record`], without loading the
//! library, so no plugin code runs and the reader's C library or architecture
//! never has to match the plugin's.
//!
//! The record layout (little-endian) is
//!
//! | offset | size | field |
//! | --- | --- | --- |
//! | 0 | 8 | [`MAGIC`] |
//! | 8 | 4 | record format ([`FORMAT_VERSION`]) |
//! | 12 | 4 | shared ABI version of the descriptor |
//! | 16 | 8 | descriptor capabilities |
//! | 24 | 4 | metadata length `n` |
//! | 28 | `n` | metadata: the JSON the descriptor's `metadata` operation returns |
//!
//! A record with no metadata (`n == 0`) belongs to a library built outside
//! the packager, before the metadata was evaluated.
//!
//! This crate has no dependencies: the packager compiles it with plain
//! `rustc` from the BMUX checkout a consumer pins.

pub mod object;
pub mod observe;

use std::fmt::{self, Write as _};

/// First bytes of every record.
pub const MAGIC: [u8; 8] = *b"BMUXPLGM";
/// Record layout version this crate writes and reads.
pub const FORMAT_VERSION: u32 = 1;
/// Bytes before the metadata.
pub const HEADER_LEN: usize = 28;
/// Largest metadata a record holds (the descriptor's own buffer limit).
pub const MAX_METADATA_BYTES: usize = 1024 * 1024;

/// ELF section holding the record.
pub const ELF_SECTION: &str = ".bmux_plugin";
/// Mach-O segment holding the record.
pub const MACHO_SEGMENT: &str = "__DATA";
/// Mach-O section holding the record.
pub const MACHO_SECTION: &str = "__bmux_plugin";
/// PE section holding the record (image section names are at most 8 bytes).
pub const PE_SECTION: &str = ".bmuxplg";

/// The decoded record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Shared ABI version the descriptor declares.
    pub abi_version: u32,
    /// Descriptor capabilities.
    pub capabilities: u64,
    /// Metadata JSON bytes; empty when it was never evaluated.
    pub metadata: Vec<u8>,
}

/// Why a file has no usable record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Not an ELF, Mach-O or PE file, or a structure lies outside the file.
    Malformed(String),
    /// The file has no record section.
    Missing,
    /// The section exists but holds no valid record.
    InvalidRecord(String),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(reason) => write!(formatter, "malformed object file: {reason}"),
            Self::Missing => formatter.write_str(
                "the library carries no bmux plugin metadata section; package it with the bmux plugin packager",
            ),
            Self::InvalidRecord(reason) => write!(formatter, "invalid plugin metadata record: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

/// Length of the record holding `metadata`.
#[must_use]
pub const fn record_len(metadata: &[u8]) -> usize {
    HEADER_LEN + metadata.len()
}

/// The record bytes, built at compile time by the SDK's packaged entry.
///
/// # Panics
/// Panics (at compile time, in a `static` initializer) when `N` is not
/// [`record_len`] of `metadata` or the metadata exceeds [`MAX_METADATA_BYTES`].
#[must_use]
pub const fn encode_record<const N: usize>(
    abi_version: u32,
    capabilities: u64,
    metadata: &[u8],
) -> [u8; N] {
    assert!(N == record_len(metadata), "record length mismatch");
    assert!(
        metadata.len() <= MAX_METADATA_BYTES,
        "plugin metadata exceeds the record limit"
    );
    let mut out = [0u8; N];
    let mut index = 0;
    while index < MAGIC.len() {
        out[index] = MAGIC[index];
        index += 1;
    }
    write_u32(&mut out, 8, FORMAT_VERSION);
    write_u32(&mut out, 12, abi_version);
    let capabilities = capabilities.to_le_bytes();
    let mut index = 0;
    while index < 8 {
        out[16 + index] = capabilities[index];
        index += 1;
    }
    #[allow(clippy::cast_possible_truncation)] // bounded by MAX_METADATA_BYTES above
    write_u32(&mut out, 24, metadata.len() as u32);
    let mut index = 0;
    while index < metadata.len() {
        out[HEADER_LEN + index] = metadata[index];
        index += 1;
    }
    out
}

const fn write_u32(out: &mut [u8], at: usize, value: u32) {
    let bytes = value.to_le_bytes();
    out[at] = bytes[0];
    out[at + 1] = bytes[1];
    out[at + 2] = bytes[2];
    out[at + 3] = bytes[3];
}

/// Decode the single record in a section's bytes.
///
/// The section may be padded; the record is found by its magic and must be
/// the only one.
///
/// # Errors
/// [`Error::InvalidRecord`] when no record, more than one, or a truncated or
/// unsupported one is found.
pub fn decode_record(section: &[u8]) -> Result<Record, Error> {
    let starts = section
        .windows(MAGIC.len())
        .enumerate()
        .filter(|(_, window)| *window == MAGIC)
        .map(|(start, _)| start)
        .collect::<Vec<_>>();
    let start = match starts.as_slice() {
        [] => return Err(Error::InvalidRecord("no record in the section".into())),
        [start] => *start,
        _ => return Err(Error::InvalidRecord("more than one record".into())),
    };
    let record = &section[start..];
    if record.len() < HEADER_LEN {
        return Err(Error::InvalidRecord("truncated header".into()));
    }
    let format = u32_at(record, 8);
    if format != FORMAT_VERSION {
        return Err(Error::InvalidRecord(format!(
            "unsupported record format {format}"
        )));
    }
    let length = u32_at(record, 24) as usize;
    if length > MAX_METADATA_BYTES {
        return Err(Error::InvalidRecord("oversized metadata".into()));
    }
    let metadata = record
        .get(HEADER_LEN..HEADER_LEN + length)
        .ok_or_else(|| Error::InvalidRecord("truncated metadata".into()))?;
    let mut capabilities = [0u8; 8];
    capabilities.copy_from_slice(&record[16..24]);
    Ok(Record {
        abi_version: u32_at(record, 12),
        capabilities: u64::from_le_bytes(capabilities),
        metadata: metadata.to_vec(),
    })
}

const fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The record a library file carries, read without loading it.
///
/// # Errors
/// [`Error::Malformed`] for a file that is not a well-formed ELF, Mach-O or
/// PE file, [`Error::Missing`] when it has no record section, and
/// [`Error::InvalidRecord`] when the section holds no valid record.
pub fn read_record(file: &[u8]) -> Result<Record, Error> {
    let sections = object::record_sections(file)?;
    let mut records = Vec::new();
    for section in sections {
        records.push(decode_record(section)?);
    }
    match records.split_first() {
        None => Err(Error::Missing),
        Some((first, rest)) => {
            if rest.iter().any(|other| other != first) {
                return Err(Error::InvalidRecord(
                    "the slices of a universal binary carry different records".into(),
                ));
            }
            Ok(first.clone())
        }
    }
}

/// `bytes` as a JSON string literal.
#[must_use]
pub fn json_string(bytes: &str) -> String {
    let mut out = String::with_capacity(bytes.len() + 2);
    out.push('"');
    for character in bytes.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if u32::from(control) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(control));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// The JSON the packager reads: `{"version", "capabilities", "metadata"}`,
/// the shape of an observed shared descriptor. The metadata is embedded
/// verbatim (it is itself JSON).
///
/// # Errors
/// [`Error::InvalidRecord`] when the record holds no metadata or metadata that
/// is not UTF-8.
pub fn observation_json(
    abi_version: u32,
    capabilities: u64,
    metadata: &[u8],
) -> Result<String, Error> {
    if metadata.is_empty() {
        return Err(Error::InvalidRecord(
            "the record holds no metadata; the library was built outside the plugin packager"
                .into(),
        ));
    }
    let metadata = std::str::from_utf8(metadata)
        .map_err(|_| Error::InvalidRecord("metadata is not UTF-8".into()))?;
    Ok(format!(
        "{{\"version\":{abi_version},\"capabilities\":{capabilities},\"metadata\":{metadata}}}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_round_trips() {
        const METADATA: &[u8] = br#"{"plugin_id":"a"}"#;
        static RECORD: [u8; record_len(METADATA)] = encode_record(3, 32767, METADATA);
        let decoded = decode_record(&RECORD).unwrap();
        assert_eq!(
            decoded,
            Record {
                abi_version: 3,
                capabilities: 32767,
                metadata: METADATA.to_vec(),
            }
        );
        let mut padded = vec![0u8; 13];
        padded.extend_from_slice(&RECORD);
        padded.extend_from_slice(&[0; 7]);
        assert_eq!(decode_record(&padded).unwrap(), decoded);
    }

    #[test]
    fn empty_metadata_is_a_record_without_an_observation() {
        let record: [u8; HEADER_LEN] = encode_record(3, 1, b"");
        let decoded = decode_record(&record).unwrap();
        assert_eq!(decoded.metadata, Vec::<u8>::new());
        assert!(observation_json(3, 1, &decoded.metadata).is_err());
    }

    #[test]
    fn invalid_records_are_rejected() {
        let record: [u8; HEADER_LEN + 2] = encode_record(3, 1, b"{}");
        assert!(decode_record(&record[..=HEADER_LEN]).is_err());
        assert!(decode_record(&record[..10]).is_err());
        assert!(decode_record(&[0; 64]).is_err());
        let mut twice = record.to_vec();
        twice.extend_from_slice(&record);
        assert!(decode_record(&twice).is_err());
        let mut future = record;
        future[8] = 2;
        assert!(decode_record(&future).is_err());
        // Every truncation fails cleanly.
        for end in 0..record.len() {
            assert!(decode_record(&record[..end]).is_err());
        }
    }

    #[test]
    fn observation_embeds_metadata_verbatim() {
        assert_eq!(
            observation_json(3, 31, br#"{"a":1}"#).unwrap(),
            r#"{"version":3,"capabilities":31,"metadata":{"a":1}}"#
        );
        assert!(observation_json(3, 31, &[0xff]).is_err());
    }

    #[test]
    fn json_strings_escape_controls() {
        assert_eq!(json_string("a\"b\\\n\u{1}"), r#""a\"b\\\n\u0001""#);
    }
}
