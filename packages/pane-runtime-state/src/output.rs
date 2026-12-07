//! The `OutputRead` record: one read of a pane's output stream.

/// Result of a single pane output read.
///
/// - `bytes` is the newly-available output slice.
/// - `stream_start` / `stream_end` describe the absolute byte range
///   within the pane's output stream that this slice covers (used by
///   tests + recording to order chunks).
/// - `retained_start` is the oldest cursor still available from the source.
/// - `source_end` is the source tail observed by this read and allows callers
///   to distinguish a bounded partial response from a complete response.
/// - `stream_gap` is `true` when the requested cursor position
///   has been evicted from the output buffer's ring; the caller
///   should treat the returned bytes as discontinuous from the
///   previous read (and typically resync state).
#[derive(Debug, Clone, Default)]
pub struct OutputRead {
    pub bytes: Vec<u8>,
    pub retained_start: u64,
    pub stream_start: u64,
    pub stream_end: u64,
    pub source_end: u64,
    pub stream_gap: bool,
}

impl OutputRead {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty() && !self.stream_gap
    }
}

#[cfg(test)]
mod tests {
    use super::OutputRead;

    #[test]
    fn output_read_is_empty_when_no_bytes_and_no_gap() {
        let read = OutputRead::default();
        assert!(read.is_empty());

        let with_bytes = OutputRead {
            bytes: vec![1, 2, 3],
            ..OutputRead::default()
        };
        assert!(!with_bytes.is_empty());

        let with_gap = OutputRead {
            stream_gap: true,
            ..OutputRead::default()
        };
        assert!(!with_gap.is_empty());
    }
}
