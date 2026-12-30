//! The console messages a page has logged and its host has not taken yet, held to a bound.

use std::collections::VecDeque;
use std::fmt::Write as _;

use crate::models::ConsoleMessage;

/// Messages kept: older ones go first.
const MAX_MESSAGES: usize = 1000;
/// The text of all messages kept, in bytes: older ones go first.
const MAX_BYTES: usize = 2 * 1024 * 1024;
/// The text of one message, in bytes: the rest is cut off, with a note.
const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// The address of the script of a message, in bytes: the rest is cut off.
const MAX_URL_BYTES: usize = 2048;

/// The latest console messages of a page.
#[derive(Debug, Default)]
pub struct ConsoleBuffer {
    messages: VecDeque<ConsoleMessage>,
    /// The bytes their text holds.
    bytes: usize,
}

impl ConsoleBuffer {
    /// Keeps `message` (from [`bounded`]), dropping the oldest ones past the bounds.
    pub fn push(&mut self, message: ConsoleMessage) {
        self.bytes += bytes_of(&message);
        self.messages.push_back(message);
        while self.messages.len() > MAX_MESSAGES || self.bytes > MAX_BYTES {
            let Some(oldest) = self.messages.pop_front() else {
                break;
            };
            self.bytes -= bytes_of(&oldest);
        }
    }

    /// The messages kept, oldest first; the buffer is empty afterwards.
    pub fn take(&mut self) -> Vec<ConsoleMessage> {
        self.bytes = 0;
        std::mem::take(&mut self.messages).into()
    }
}

fn bytes_of(message: &ConsoleMessage) -> usize {
    message.text.len() + message.source.as_ref().map_or(0, |place| place.url.len())
}

/// `message` with its text and address cut to the length a page's messages may have.
pub fn bounded(mut message: ConsoleMessage) -> ConsoleMessage {
    if let Some(place) = &mut message.source
        && place.url.len() > MAX_URL_BYTES
    {
        place
            .url
            .truncate(place.url.floor_char_boundary(MAX_URL_BYTES));
        place.url.push('…');
        place.url.shrink_to_fit();
    }
    let length = message.text.len();
    if length > MAX_MESSAGE_BYTES {
        let end = message.text.floor_char_boundary(MAX_MESSAGE_BYTES);
        message.text.truncate(end);
        let _ = write!(message.text, "… ({} more bytes)", length - end);
        message.text.shrink_to_fit();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::{ConsoleBuffer, MAX_BYTES, MAX_MESSAGE_BYTES, MAX_MESSAGES, bounded};
    use crate::models::{ConsoleLevel, ConsoleMessage};

    fn message(text: String) -> ConsoleMessage {
        ConsoleMessage {
            level: ConsoleLevel::Info,
            text,
            source: None,
        }
    }

    #[test]
    fn the_latest_messages_stay() {
        let mut buffer = ConsoleBuffer::default();
        for i in 0..MAX_MESSAGES + 5 {
            buffer.push(message(i.to_string()));
        }
        let kept = buffer.take();
        assert_eq!(kept.len(), MAX_MESSAGES);
        assert_eq!(kept[0].text, "5");
        assert_eq!(buffer.take(), []);
    }

    #[test]
    fn long_messages_push_older_ones_out() {
        let mut buffer = ConsoleBuffer::default();
        for _ in 0..200 {
            buffer.push(message("x".repeat(MAX_MESSAGE_BYTES)));
        }
        let kept = buffer.take();
        assert_eq!(kept.len(), MAX_BYTES / MAX_MESSAGE_BYTES);
        // (Taking starts the count again.)
        buffer.push(message("y".to_string()));
        assert_eq!(buffer.take().len(), 1);
    }

    #[test]
    fn a_long_message_says_what_is_missing() {
        assert_eq!(bounded(message("short".to_string())).text, "short");
        // (Two bytes each, and an odd start: the cut falls inside a character.)
        let text = bounded(message(format!("a{}", "é".repeat(MAX_MESSAGE_BYTES)))).text;
        assert!(
            text.ends_with(&format!("… ({} more bytes)", MAX_MESSAGE_BYTES + 2)),
            "{}",
            text.len()
        );
        assert!(text.len() < MAX_MESSAGE_BYTES + 64);
    }
}
