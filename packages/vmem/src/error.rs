//! Errors.

use core::fmt;

/// The result type of this crate.
pub type Result<T> = core::result::Result<T, Error>;

/// What went wrong with a virtual memory operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The requested size is zero, or too large for the address space once rounded up.
    InvalidSize,
    /// The alignment is not a power of two.
    InvalidAlignment,
    /// The granule is not a power of two at least the page size.
    InvalidGranule,
    /// A range's offset or length is not a multiple of the reservation's granule.
    Misaligned,
    /// A range extends past the end of the reservation.
    OutOfRange,
    /// The operation needs a committed range and part of it is not committed.
    NotCommitted,
    /// The system could not provide the address space or memory (commit limit, map count
    /// limit or exhausted address space).
    OutOfMemory,
    /// Any other operating system error, by its raw code (`errno` or `GetLastError`).
    Os(i32),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSize => f.write_str("invalid reservation size"),
            Self::InvalidAlignment => f.write_str("alignment is not a power of two"),
            Self::InvalidGranule => {
                f.write_str("granule is not a power of two at least the page size")
            }
            Self::Misaligned => f.write_str("range is not aligned to the reservation's granule"),
            Self::OutOfRange => f.write_str("range extends past the end of the reservation"),
            Self::NotCommitted => f.write_str("range is not committed"),
            Self::OutOfMemory => f.write_str("out of memory or address space"),
            Self::Os(code) => write!(
                f,
                "virtual memory operation failed: {}",
                std::io::Error::from_raw_os_error(*code)
            ),
        }
    }
}

impl std::error::Error for Error {}
