//! Byte ranges into the parsed text.

use std::ops::Range;

/// A byte range `start..end` of the input.
#[derive(Copy, Clone, Default, PartialEq, Eq, Debug)]
pub(crate) struct Span {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

impl Span {
    pub(crate) const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// The empty span where this one starts.
    pub(crate) const fn before(self) -> Self {
        Self::new(self.start, self.start)
    }

    /// The empty span where this one ends.
    pub(crate) const fn after(self) -> Self {
        Self::new(self.end, self.end)
    }

    /// From this span's start to `later`'s end.
    pub(crate) const fn append(self, later: Self) -> Self {
        Self::new(self.start, later.end)
    }

    /// Moves a span relative to a token to be relative to the whole input.
    pub(crate) const fn offset(self, by: usize) -> Self {
        Self::new(self.start + by, self.end + by)
    }

    pub(crate) const fn range(self) -> Range<usize> {
        self.start..self.end
    }
}
