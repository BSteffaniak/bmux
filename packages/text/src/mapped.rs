//! Text produced by a transformation, with a map from output bytes back to source bytes.

use core::ops::Range;

/// A transformed string that remembers where each output byte came from.
///
/// Transformations such as white space collapsing and `text-transform` change string lengths;
/// layout needs the source offsets to map fragments, selections and hit tests back to the DOM.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MappedText {
    text: String,
    /// `source[i]` is the source byte offset of output byte `i`; one extra entry holds the
    /// source length.
    source: Vec<usize>,
}

impl MappedText {
    /// An identity mapping of `text`.
    #[must_use]
    pub fn identity(text: &str) -> Self {
        let mut source: Vec<usize> = (0..=text.len()).collect();
        source.shrink_to_fit();
        Self {
            text: text.to_owned(),
            source,
        }
    }

    /// An empty mapped text whose source is `source_len` bytes long.
    #[must_use]
    pub fn with_source_len(source_len: usize) -> Self {
        Self {
            text: String::new(),
            source: vec![source_len],
        }
    }

    /// The output text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Consume into the output text.
    #[must_use]
    pub fn into_string(self) -> String {
        self.text
    }

    /// Append `piece`, all of which maps to the source offset `source`.
    pub fn push_str(&mut self, piece: &str, source: usize) {
        let end = self.source.pop().unwrap_or(0);
        self.text.push_str(piece);
        self.source
            .extend(core::iter::repeat_n(source, piece.len()));
        self.source.push(end);
    }

    /// Append one character mapped to the source offset `source`.
    pub fn push(&mut self, ch: char, source: usize) {
        let mut buffer = [0; 4];
        self.push_str(ch.encode_utf8(&mut buffer), source);
    }

    /// Set the source length recorded after the last output byte.
    pub fn set_source_end(&mut self, end: usize) {
        if let Some(last) = self.source.last_mut() {
            *last = end;
        }
    }

    /// The source byte offset of output byte offset `offset` (`offset <= len`).
    #[must_use]
    pub fn source_offset(&self, offset: usize) -> usize {
        self.source[offset.min(self.source.len() - 1)]
    }

    /// The source byte range covered by an output byte range.
    #[must_use]
    pub fn source_range(&self, range: Range<usize>) -> Range<usize> {
        let start = self.source_offset(range.start);
        let end = if range.end >= self.text.len() {
            self.source_offset(self.text.len())
        } else {
            self.source_offset(range.end)
        };
        start..end.max(start)
    }

    /// Re-map through an earlier stage: `self` was produced from `earlier`'s output.
    #[must_use]
    pub fn compose(mut self, earlier: &Self) -> Self {
        for offset in &mut self.source {
            *offset = earlier.source_offset(*offset);
        }
        self
    }
}
