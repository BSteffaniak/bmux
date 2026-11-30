//! The replay marker: a private OSC naming a frame and when it was written, which a terminal
//! ignores. `bmux-bench replay` puts one in each frame it plays; an attach client run with
//! `BMUX_REPLAY_LOG` logs when the host frame showing it is written, for end-to-end latency.

/// Start of a replay marker.
pub const PREFIX: &[u8] = b"\x1b]7771;bmux-replay;";

/// The marker for frame `frame` written at `written_ns` (nanoseconds since the Unix epoch).
#[must_use]
pub fn marker(frame: u64, written_ns: u128) -> Vec<u8> {
    let mut bytes = PREFIX.to_vec();
    bytes.extend_from_slice(format!("{frame};{written_ns}\x07").as_bytes());
    bytes
}

/// The complete markers in `bytes`: frame and write time of each, in order.
#[must_use]
pub fn markers(bytes: &[u8]) -> Vec<(u64, u128)> {
    let mut found = Vec::new();
    let mut rest = bytes;
    while let Some(start) = rest
        .windows(PREFIX.len())
        .position(|window| window == PREFIX)
    {
        rest = &rest[start + PREFIX.len()..];
        let Some(end) = rest.iter().position(|byte| *byte == 0x07) else {
            break;
        };
        let fields = std::str::from_utf8(&rest[..end]).ok().and_then(|text| {
            let (frame, written) = text.split_once(';')?;
            Some((frame.parse().ok()?, written.parse().ok()?))
        });
        found.extend(fields);
        rest = &rest[end + 1..];
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_are_found_again_in_order_and_a_cut_off_one_is_not() {
        let mut bytes = b"text".to_vec();
        bytes.extend_from_slice(&marker(7, 123_456_789));
        bytes.extend_from_slice(b"\x1b[?2026l");
        bytes.extend_from_slice(&marker(8, 1));
        // Malformed fields are skipped, not reported.
        bytes.extend_from_slice(PREFIX);
        bytes.extend_from_slice(b"x;1\x07");
        bytes.extend_from_slice(&marker(9, 2)[..PREFIX.len() + 2]);
        assert_eq!(markers(&bytes), [(7, 123_456_789), (8, 1)]);
        assert_eq!(marker(3, 4), b"\x1b]7771;bmux-replay;3;4\x07");
    }
}
