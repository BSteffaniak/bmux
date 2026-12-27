//! A program's terminal input, decoded: keys, mouse, pastes, and the two
//! sequences that tell the engine where its input and its output have come to.

use crate::drive::keys::{Key, KeyPress, Mods};

/// What a program is told of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Key(KeyPress),
    Mouse(Mouse),
    Paste(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mouse {
    pub kind: MouseKind,
    /// 0-based, in the program's own screen.
    pub col: usize,
    pub row: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Down(MouseButton),
    Up(MouseButton),
    Drag(MouseButton),
    Move,
    WheelUp,
    WheelDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

impl MouseButton {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
        }
    }
}

/// One thing found in the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded {
    Event(Event),
    /// [`marker`] number n: all input sent before it is in.
    Marker(u64),
    /// The answer to [`OUTPUT_QUERY`]: the terminal took all output before it.
    OutputTaken,
}

/// Input no keyboard sends, for the engine to follow what it sent.
pub fn marker(number: u64) -> Vec<u8> {
    format!("\x1b[?9746;{number}~").into_bytes()
}

const MARKER_START: &[u8] = b"\x1b[?9746;";

/// Ask the terminal for the cursor in the form that no key looks like. It
/// answers once it has taken everything written before.
pub const OUTPUT_QUERY: &[u8] = b"\x1b[?6n";

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// Decodes input as it comes in, in pieces of any size.
#[derive(Debug, Default)]
pub struct Decoder {
    buffer: Vec<u8>,
}

/// What the start of the buffer holds.
enum Token {
    Found(usize, Option<Decoded>),
    /// The rest of it has not come in.
    Incomplete,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// Everything that is complete. With `whole` the input so far ends where a
    /// key does, so an escape at its end is the Escape key and not the start of
    /// a sequence.
    pub fn take(&mut self, whole: bool) -> Vec<Decoded> {
        let mut found = Vec::new();
        let mut at = 0;
        while at < self.buffer.len() {
            match token(&self.buffer[at..]) {
                Token::Found(length, decoded) => {
                    at += length;
                    found.extend(decoded);
                }
                Token::Incomplete if whole && self.buffer[at..] == [0x1b] => {
                    at += 1;
                    found.push(key(Key::Escape, Mods::default()));
                }
                Token::Incomplete => break,
            }
        }
        self.buffer.drain(..at);
        found
    }
}

const fn key(key: Key, mods: Mods) -> Decoded {
    Decoded::Event(Event::Key(KeyPress { key, mods }))
}

fn token(bytes: &[u8]) -> Token {
    if bytes[0] == 0x1b {
        return escape(bytes);
    }
    character(bytes)
}

fn character(bytes: &[u8]) -> Token {
    let plain = Mods::default();
    let ctrl = Mods {
        ctrl: true,
        ..plain
    };
    let single = |found| Token::Found(1, Some(found));
    match bytes[0] {
        b'\r' => single(key(Key::Enter, plain)),
        b'\t' => single(key(Key::Tab, plain)),
        0x7f => single(key(Key::Backspace, plain)),
        0 => single(key(Key::Space, ctrl)),
        b' ' => single(key(Key::Space, plain)),
        byte @ 1..=26 => single(key(Key::Char(char::from(byte - 1 + b'a')), ctrl)),
        byte @ 0x1c..=0x1f => single(key(Key::Char(char::from(byte + 0x40)), ctrl)),
        first => {
            let length = match first {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => 1,
            };
            let Some(encoded) = bytes.get(..length) else {
                return Token::Incomplete;
            };
            // Bytes of no character are dropped one by one.
            std::str::from_utf8(encoded)
                .ok()
                .and_then(|text| text.chars().next())
                .map_or(Token::Found(1, None), |c| {
                    Token::Found(length, Some(key(Key::Char(c), plain)))
                })
        }
    }
}

fn escape(bytes: &[u8]) -> Token {
    match bytes.get(1) {
        None => Token::Incomplete,
        Some(b'[') => control_sequence(bytes),
        Some(b'O') => {
            let Some(&letter) = bytes.get(2) else {
                return Token::Incomplete;
            };
            letter_key(letter).map_or_else(
                || {
                    let alt = Mods {
                        alt: true,
                        ..Mods::default()
                    };
                    Token::Found(2, Some(key(Key::Char('O'), alt)))
                },
                |found| Token::Found(3, Some(key(found, Mods::default()))),
            )
        }
        // A pressed Escape, then whatever follows.
        Some(0x1b) => Token::Found(1, Some(key(Key::Escape, Mods::default()))),
        Some(_) => match character(&bytes[1..]) {
            Token::Found(length, Some(Decoded::Event(Event::Key(mut press)))) => {
                press.mods.alt = true;
                Token::Found(length + 1, Some(Decoded::Event(Event::Key(press))))
            }
            Token::Found(length, _) => Token::Found(length + 1, None),
            Token::Incomplete => Token::Incomplete,
        },
    }
}

fn control_sequence(bytes: &[u8]) -> Token {
    if bytes.starts_with(PASTE_START) {
        let body = &bytes[PASTE_START.len()..];
        // A paste never swallows a marker: one that has no end ends there.
        let end = (0..body.len()).find_map(|at| {
            let rest = &body[at..];
            if rest.starts_with(PASTE_END) {
                Some((at, PASTE_END.len()))
            } else {
                rest.starts_with(MARKER_START).then_some((at, 0))
            }
        });
        return end.map_or(Token::Incomplete, |(length, end)| {
            let text = String::from_utf8_lossy(&body[..length]).into_owned();
            Token::Found(
                PASTE_START.len() + length + end,
                Some(Decoded::Event(Event::Paste(text))),
            )
        });
    }
    let Some(end) = bytes[2..]
        .iter()
        .position(|byte| !(0x20..=0x3f).contains(byte))
    else {
        return Token::Incomplete;
    };
    let last = bytes[2 + end];
    if !(0x40..=0x7e).contains(&last) {
        // Broken off; what broke it off is input of its own.
        return Token::Found(2 + end, None);
    }
    let parameters = std::str::from_utf8(&bytes[2..2 + end]).unwrap_or_default();
    Token::Found(end + 3, sequence(parameters, last))
}

fn sequence(parameters: &str, last: u8) -> Option<Decoded> {
    let numbers = |text: &str| {
        text.split(';')
            .map(|number| number.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    if let Some(private) = parameters.strip_prefix('?') {
        return match (last, numbers(private).as_slice()) {
            (b'~', &[9746, number]) => Some(Decoded::Marker(number)),
            (b'R', _) => Some(Decoded::OutputTaken),
            _ => None,
        };
    }
    if let Some(mouse) = parameters.strip_prefix('<') {
        let &[code, col, row] = numbers(mouse).as_slice() else {
            return None;
        };
        let kind = mouse_kind(code, last == b'm')?;
        let index = |number: u64| usize::try_from(number.saturating_sub(1)).ok();
        return Some(Decoded::Event(Event::Mouse(Mouse {
            kind,
            col: index(col)?,
            row: index(row)?,
        })));
    }
    let numbers = numbers(parameters);
    let mods = mods(numbers.get(1).copied().unwrap_or(1));
    let found = match last {
        b'Z' => {
            let shift = Mods {
                shift: true,
                ..Mods::default()
            };
            return Some(key(Key::Tab, shift));
        }
        b'~' => match numbers.first()? {
            1 | 7 => Key::Home,
            2 => Key::Insert,
            3 => Key::Delete,
            4 | 8 => Key::End,
            5 => Key::PageUp,
            6 => Key::PageDown,
            15 => Key::F(5),
            17 => Key::F(6),
            18 => Key::F(7),
            19 => Key::F(8),
            20 => Key::F(9),
            21 => Key::F(10),
            23 => Key::F(11),
            24 => Key::F(12),
            _ => return None,
        },
        letter => letter_key(letter)?,
    };
    Some(key(found, mods))
}

const fn letter_key(letter: u8) -> Option<Key> {
    Some(match letter {
        b'A' => Key::Up,
        b'B' => Key::Down,
        b'C' => Key::Right,
        b'D' => Key::Left,
        b'F' => Key::End,
        b'H' => Key::Home,
        b'P' => Key::F(1),
        b'Q' => Key::F(2),
        b'R' => Key::F(3),
        b'S' => Key::F(4),
        _ => return None,
    })
}

/// Modifiers as xterm numbers them: one more than their bits.
const fn mods(parameter: u64) -> Mods {
    let bits = parameter.saturating_sub(1);
    Mods {
        shift: bits & 1 != 0,
        alt: bits & 2 != 0,
        ctrl: bits & 4 != 0,
    }
}

const fn mouse_kind(code: u64, released: bool) -> Option<MouseKind> {
    if code & 64 != 0 {
        return match code & 3 {
            0 => Some(MouseKind::WheelUp),
            1 => Some(MouseKind::WheelDown),
            _ => None,
        };
    }
    let button = match code & 3 {
        0 => MouseButton::Left,
        1 => MouseButton::Middle,
        2 => MouseButton::Right,
        _ => return Some(MouseKind::Move),
    };
    Some(if released {
        MouseKind::Up(button)
    } else if code & 32 != 0 {
        MouseKind::Drag(button)
    } else {
        MouseKind::Down(button)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::keys::{KeyModes, encode_key, encode_paste, parse_key};
    use bmux_keyboard::KeyEventKind;

    fn decode(bytes: &[u8]) -> Vec<Decoded> {
        let mut decoder = Decoder::default();
        decoder.push(bytes);
        decoder.take(true)
    }

    #[test]
    fn every_key_that_bmux_sends_comes_back() {
        for name in [
            "a",
            "A",
            "漢",
            "enter",
            "tab",
            "backspace",
            "esc",
            "space",
            "up",
            "down",
            "left",
            "right",
            "home",
            "end",
            "pgup",
            "pgdn",
            "insert",
            "delete",
            "f1",
            "f4",
            "f5",
            "f12",
            "ctrl+c",
            "alt+x",
            "ctrl+space",
            "ctrl+left",
            "shift+up",
            "alt+enter",
            "shift+tab",
            "ctrl+f5",
        ] {
            let press = parse_key(name).unwrap();
            for application_cursor in [false, true] {
                let modes = KeyModes {
                    application_cursor,
                    ..KeyModes::default()
                };
                let bytes = encode_key(press, KeyEventKind::Press, modes).unwrap();
                assert_eq!(
                    decode(&bytes),
                    [Decoded::Event(Event::Key(press))],
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn input_split_anywhere_decodes_the_same() {
        let mut bytes = b"x\x1b[A\x1b[<0;5;3M\x1b[<0;5;3m".to_vec();
        bytes.extend(encode_paste("a\u{1b}[A 漢", true));
        bytes.extend("漢".as_bytes());
        bytes.extend(marker(12));
        bytes.extend(b"\x1b[?4;7R");
        let whole = decode(&bytes);
        assert_eq!(whole.len(), 8);
        assert_eq!(whole[6], Decoded::Marker(12));
        assert_eq!(whole[7], Decoded::OutputTaken);
        assert_eq!(
            whole[2],
            Decoded::Event(Event::Mouse(Mouse {
                kind: MouseKind::Down(MouseButton::Left),
                col: 4,
                row: 2
            }))
        );
        for split in 1..bytes.len() {
            let mut decoder = Decoder::default();
            decoder.push(&bytes[..split]);
            let mut found = decoder.take(false);
            decoder.push(&bytes[split..]);
            found.extend(decoder.take(true));
            assert_eq!(found, whole, "split at {split}");
        }
    }

    #[test]
    fn an_escape_before_the_marker_is_the_escape_key() {
        let mut bytes = b"\x1b".to_vec();
        bytes.extend(marker(1));
        assert_eq!(
            decode(&bytes),
            [key(Key::Escape, Mods::default()), Decoded::Marker(1)]
        );
    }

    #[test]
    fn nothing_unfinished_swallows_the_marker() {
        for unfinished in [
            &b"\x1b"[..],
            b"\x1bO",
            b"\x1b[",
            b"\x1b[1;",
            b"\x1b[200~never ended",
            b"\xe6\xbc",
        ] {
            let mut decoder = Decoder::default();
            decoder.push(unfinished);
            decoder.take(false);
            decoder.push(&marker(3));
            assert_eq!(
                decoder.take(true).last(),
                Some(&Decoded::Marker(3)),
                "{unfinished:?}"
            );
        }
    }

    #[test]
    fn unknown_sequences_are_no_keys() {
        assert_eq!(decode(b"\x1b[99~\x1b[?1;2c\xff"), []);
    }
}
