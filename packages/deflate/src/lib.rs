//! DEFLATE (RFC 1951) with zlib (RFC 1950) and gzip (RFC 1952) framing.
//!
//! Decompression takes the complete compressed input and fills caller-sized output in as
//! many steps as the caller likes, so callers bound memory and poll for cancellation.
//! Compression accepts input in pieces and appends compressed bytes as blocks complete.

pub mod checksum;
mod deflate;
pub mod inflate;
mod tables;

pub use deflate::{Deflater, Level, compress, stored_size};
pub use inflate::{InflateError, Inflater, Status, decompress};

/// The framing around DEFLATE data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Bare DEFLATE blocks.
    Raw,
    /// A two-byte header and an Adler-32 trailer (RFC 1950), as PNG and kitty use.
    Zlib,
    /// A gzip member (RFC 1952): header, CRC-32 and length trailer, as HTTP uses.
    Gzip,
}
