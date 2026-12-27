//! The event stream format (HTML section 9.2.5 and 9.2.6): what an `EventSource` receives.
//!
//! It does no I/O: bytes go in as they come, and the events they complete come out.

/// An event of a stream, as a script gets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerEvent {
    /// Its type, `message` if the stream gave none.
    pub event_type: String,
    /// Its data, whose lines are separated by LF.
    pub data: String,
    /// The last event ID when it was dispatched.
    pub last_event_id: String,
}

/// A line or the data of an event is longer than the stream's limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventTooLong(pub usize);

impl std::fmt::Display for EventTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "an event has more than {} bytes", self.0)
    }
}

impl std::error::Error for EventTooLong {}

/// The value of a line without a colon.
const NO_VALUE: &[u8] = b"";

/// Reads the events of one response.
#[derive(Debug, Clone)]
pub struct EventStream {
    /// What a line, and the data of an event, may have.
    limit: usize,
    /// What came; the part before `start` was read.
    buffer: Vec<u8>,
    start: usize,
    /// Up to where there is no end of a line.
    scanned: usize,
    /// The next line is the first, which a byte order mark can begin.
    is_first: bool,
    /// The last line ended with CR: a LF now belongs to that end.
    is_after_cr: bool,
    event_type: String,
    data: String,
    /// The `id` of the stream so far, which counts from the next blank line on.
    id: String,
    last_event_id: String,
    retry: Option<u64>,
    error: Option<EventTooLong>,
}

impl EventStream {
    /// A stream whose lines and events' data have at most `limit` bytes each. `last_event_id` is
    /// that of the stream before it, which goes on until this one gives another.
    ///
    /// (By the text of the standard every stream begins without an ID, and its first event would
    /// reset the one before. Browsers give the ID to the next stream.)
    #[must_use]
    pub fn new(limit: usize, last_event_id: &str) -> Self {
        Self {
            limit,
            buffer: Vec::new(),
            start: 0,
            scanned: 0,
            is_first: true,
            is_after_cr: false,
            event_type: String::new(),
            data: String::new(),
            id: last_event_id.to_string(),
            last_event_id: last_event_id.to_string(),
            retry: None,
            error: None,
        }
    }

    /// Adds what came next.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.drain(..self.start);
        self.scanned -= self.start;
        self.start = 0;
        self.buffer.extend_from_slice(bytes);
    }

    /// The next event that is complete.
    ///
    /// # Errors
    ///
    /// * [`EventTooLong`], from then on every time.
    pub fn next_event(&mut self) -> Result<Option<ServerEvent>, EventTooLong> {
        if let Some(error) = self.error {
            return Err(error);
        }
        let event = self.read_event();
        self.error = event.as_ref().err().copied();
        event
    }

    fn read_event(&mut self) -> Result<Option<ServerEvent>, EventTooLong> {
        while let Some((from, to)) = self.next_line()? {
            if from == to {
                if let Some(event) = self.dispatch() {
                    return Ok(Some(event));
                }
            } else {
                self.read_line(from, to)?;
            }
        }
        Ok(None)
    }

    /// Where the next line that has its end is in the buffer, without that end.
    fn next_line(&mut self) -> Result<Option<(usize, usize)>, EventTooLong> {
        if self.is_after_cr && self.start < self.buffer.len() {
            self.is_after_cr = false;
            if self.buffer[self.start] == b'\n' {
                self.start += 1;
                self.scanned = self.scanned.max(self.start);
            }
        }
        let found = self.buffer[self.scanned..]
            .iter()
            .position(|byte| matches!(byte, b'\n' | b'\r'));
        let end = found.map_or(self.buffer.len(), |at| self.scanned + at);
        self.scanned = end;
        if end - self.start > self.limit {
            return Err(EventTooLong(self.limit));
        }
        if found.is_none() {
            return Ok(None);
        }
        let mut from = self.start;
        if self.is_first && self.buffer[from..end].starts_with(b"\xef\xbb\xbf") {
            from += 3;
        }
        self.is_first = false;
        self.is_after_cr = self.buffer[end] == b'\r';
        self.start = end + 1;
        self.scanned = self.start;
        Ok(Some((from, end)))
    }

    /// Processes the field of a line that is not blank.
    fn read_line(&mut self, from: usize, to: usize) -> Result<(), EventTooLong> {
        let line = &self.buffer[from..to];
        let colon = line.iter().position(|byte| *byte == b':');
        let (name, value) = colon.map_or((line, NO_VALUE), |at| {
            let value = &line[at + 1..];
            (&line[..at], value.strip_prefix(b" ").unwrap_or(value))
        });
        match name {
            b"event" => self.event_type = String::from_utf8_lossy(value).into_owned(),
            b"data" => {
                let value = String::from_utf8_lossy(value);
                if self.data.len() + value.len() > self.limit {
                    return Err(EventTooLong(self.limit));
                }
                self.data.push_str(&value);
                self.data.push('\n');
            }
            b"id" if !value.contains(&0) => self.id = String::from_utf8_lossy(value).into_owned(),
            b"retry" if !value.is_empty() && value.iter().all(u8::is_ascii_digit) => {
                self.retry = Some(value.iter().fold(0, |ms: u64, digit| {
                    ms.saturating_mul(10)
                        .saturating_add(u64::from(digit - b'0'))
                }));
            }
            // A comment (no name), or a field nobody knows.
            _ => {}
        }
        Ok(())
    }

    /// A blank line: the end of an event, which is none without data.
    fn dispatch(&mut self) -> Option<ServerEvent> {
        self.last_event_id.clone_from(&self.id);
        let event_type = std::mem::take(&mut self.event_type);
        let mut data = std::mem::take(&mut self.data);
        // The last line's LF.
        data.pop()?;
        Some(ServerEvent {
            event_type: if event_type.is_empty() {
                "message".to_string()
            } else {
                event_type
            },
            data,
            last_event_id: self.last_event_id.clone(),
        })
    }

    /// The ID to go on from in another stream.
    #[must_use]
    pub fn last_event_id(&self) -> &str {
        &self.last_event_id
    }

    /// The pause before another stream, in milliseconds, if this one gave one since the last
    /// call.
    pub const fn take_retry(&mut self) -> Option<u64> {
        self.retry.take()
    }

    /// The bytes it holds.
    #[must_use]
    pub const fn held_bytes(&self) -> usize {
        self.buffer.capacity()
            + self.data.capacity()
            + self.event_type.capacity()
            + self.id.capacity()
            + self.last_event_id.capacity()
    }
}

#[cfg(test)]
mod tests {
    use super::{EventStream, EventTooLong, ServerEvent};

    /// The events of `pieces`, as `type|data|id`.
    fn read(pieces: &[&[u8]]) -> Vec<String> {
        let mut stream = EventStream::new(1000, "");
        let mut events = Vec::new();
        for piece in pieces {
            stream.push(piece);
            while let Some(event) = stream.next_event().unwrap() {
                let ServerEvent {
                    event_type,
                    data,
                    last_event_id,
                } = event;
                events.push(format!("{event_type}|{data}|{last_event_id}"));
            }
        }
        events
    }

    /// The events of `text`, which are the same however it is cut.
    fn events(text: impl AsRef<[u8]>) -> Vec<String> {
        let text = text.as_ref();
        let whole = read(&[text]);
        for at in 0..=text.len() {
            assert_eq!(read(&[&text[..at], &text[at..]]), whole, "cut at {at}");
        }
        let bytes: Vec<&[u8]> = text.chunks(1).collect();
        assert_eq!(read(&bytes), whole, "byte by byte");
        whole
    }

    #[test]
    fn events_end_with_a_blank_line() {
        assert_eq!(
            events("data: one\n\ndata: two\n\n"),
            ["message|one|", "message|two|"]
        );
        assert_eq!(events("data: one\n\ndata: lost\n"), ["message|one|"]);
        assert_eq!(events("\n\n\nevent: x\n\n:\n\n"), [""; 0]);
        // An event without data takes its type along.
        assert_eq!(events("event: x\n\ndata: a\n\n"), ["message|a|"]);
        assert_eq!(
            events("event: x\nevent: y\ndata: a\n\ndata: b\n\n"),
            ["y|a|", "message|b|"]
        );
        assert_eq!(events("event: x\nevent\ndata: a\n\n"), ["message|a|"]);
    }

    #[test]
    fn lines_end_in_three_ways() {
        let expected = ["message|a\nb|", "message|c|"];
        for end in ["\n", "\r", "\r\n"] {
            let text = "data: a\ndata: b\n\ndata: c\n\n".replace('\n', end);
            assert_eq!(events(&text), expected, "{end:?}");
        }
        assert_eq!(
            events("data: a\r\rdata: c\r\n\n"),
            ["message|a|", "message|c|"]
        );
        // CR alone is an end already.
        assert_eq!(read(&[b"data: a\r\r"]), ["message|a|"]);
        assert_eq!(
            read(&[b"data: a\r\n\r", b"\ndata: b\r\n\r\n"]),
            ["message|a|", "message|b|"]
        );
    }

    #[test]
    fn fields_are_read_as_the_standard_has_it() {
        assert_eq!(events("data:a\n\n"), ["message|a|"]);
        assert_eq!(events("data:  a \n\n"), ["message| a |"]);
        assert_eq!(events("data: a: b\n\n"), ["message|a: b|"]);
        assert_eq!(events("data\n\n"), ["message||"]);
        assert_eq!(events("data\ndata\n\n"), ["message|\n|"]);
        assert_eq!(
            events(": note\ndata: a\n:\nother: b\nDATA: c\n data: d\n\n"),
            ["message|a|"]
        );
        assert_eq!(
            events("data: \u{1f980}\u{fc}\0\n\n"),
            ["message|\u{1f980}\u{fc}\0|"]
        );
        assert_eq!(
            events(b"data: \xe2\x82\ndata: \xff\n\n"),
            ["message|\u{fffd}\n\u{fffd}|"]
        );
    }

    #[test]
    fn one_byte_order_mark_is_dropped() {
        assert_eq!(events("\u{feff}data: a\n\n"), ["message|a|"]);
        assert_eq!(
            events("\u{feff}\u{feff}data: a\n\ndata: b\n\n"),
            ["message|b|"]
        );
        assert_eq!(events("\n\u{feff}data: a\n\n"), [""; 0]);
        assert_eq!(events("data: \u{feff}a\n\n"), ["message|\u{feff}a|"]);
    }

    #[test]
    fn ids_go_on_until_another() {
        let text = "id: 1\ndata: a\n\ndata: b\n\nid: x\0y\ndata: c\n\nid\ndata: d\n\n";
        assert_eq!(
            events(text),
            ["message|a|1", "message|b|1", "message|c|1", "message|d|"]
        );
        let mut stream = EventStream::new(100, "before");
        stream.push(b"data: a\n\nid: 7\n");
        let event = stream.next_event().unwrap().unwrap();
        assert_eq!(event.last_event_id, "before");
        // It counts only from the blank line on, which needs no data.
        assert_eq!(stream.next_event(), Ok(None));
        assert_eq!(stream.last_event_id(), "before");
        stream.push(b"\n");
        assert_eq!(stream.next_event(), Ok(None));
        assert_eq!(stream.last_event_id(), "7");
    }

    #[test]
    fn retry_takes_digits_only() {
        let retry = |text: &str| {
            let mut stream = EventStream::new(100, "");
            stream.push(text.as_bytes());
            assert_eq!(stream.next_event(), Ok(None));
            stream.take_retry()
        };
        assert_eq!(retry("retry: 250\n"), Some(250));
        assert_eq!(retry("retry: 007\n"), Some(7));
        assert_eq!(retry("retry: 99999999999999999999999999\n"), Some(u64::MAX));
        for wrong in ["", "-1", "+1", "1.5", "1e3", " 1", "1 ", "0x1", "\u{661}"] {
            assert_eq!(
                retry(&format!("retry: 5\nretry: {wrong}\n")),
                Some(5),
                "{wrong:?}"
            );
        }
        assert_eq!(retry("retry: 250"), None);
    }

    #[test]
    fn lines_and_events_are_bounded() {
        let result = |text: &str| {
            let mut stream = EventStream::new(20, "");
            for byte in text.as_bytes() {
                stream.push(&[*byte]);
                stream.next_event()?;
            }
            // (The same at once.)
            let mut whole = EventStream::new(20, "");
            whole.push(text.as_bytes());
            while whole.next_event()?.is_some() {}
            Ok::<_, EventTooLong>(())
        };
        let too_long = Err(EventTooLong(20));
        assert_eq!(result(&"x".repeat(20)), Ok(()));
        assert_eq!(result(&"x".repeat(21)), too_long);
        assert_eq!(result(&format!(":{}\n", "x".repeat(20))), too_long);
        assert_eq!(result(&"data: 123456789\n".repeat(2)), Ok(()));
        assert_eq!(result(&"data: 123456789\n".repeat(3)), too_long);
        // Lines without text count, too.
        assert_eq!(result(&"data\n".repeat(21)), Ok(()));
        assert_eq!(result(&"data\n".repeat(22)), too_long);
        assert_eq!(result(&"data: 123456789\n\n".repeat(50)), Ok(()));
        let mut stream = EventStream::new(3, "");
        stream.push(b"data: a\n\n");
        assert_eq!(stream.next_event(), Err(EventTooLong(3)));
        assert_eq!(stream.next_event(), Err(EventTooLong(3)));
    }

    #[test]
    fn what_was_read_is_not_held() {
        let mut stream = EventStream::new(1000, "");
        for _ in 0..10_000 {
            stream.push(b"id: 1\nevent: ping\ndata: 0123456789\n\n");
            assert!(stream.next_event().unwrap().is_some());
        }
        assert!(stream.held_bytes() < 1000, "{}", stream.held_bytes());
    }
}
