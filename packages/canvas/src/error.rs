//! Errors raised by context methods, named after the `DOMException` (or JavaScript error)
//! a binding throws for each.

use std::fmt;

/// Why a Canvas 2D call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasError {
    /// `IndexSizeError`: a size, radius or offset is out of range.
    IndexSize,
    /// `SyntaxError`: a string argument does not parse (colour stops, SVG data, repetition).
    Syntax,
    /// `InvalidStateError`: the source image is not usable (for example zero-sized).
    InvalidState,
    /// `NotSupportedError`.
    NotSupported,
    /// A JavaScript `TypeError` (wrong argument shapes, such as `ImageData` data length).
    Type,
    /// A JavaScript `RangeError` (allocation too large).
    Range,
}

impl CanvasError {
    /// The `DOMException` / error name a binding should throw.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::IndexSize => "IndexSizeError",
            Self::Syntax => "SyntaxError",
            Self::InvalidState => "InvalidStateError",
            Self::NotSupported => "NotSupportedError",
            Self::Type => "TypeError",
            Self::Range => "RangeError",
        }
    }
}

impl fmt::Display for CanvasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::error::Error for CanvasError {}
