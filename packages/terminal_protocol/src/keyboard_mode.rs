//! The kitty keyboard protocol's progressive enhancement flags, as a terminal keeps them for
//! the program it runs (<https://sw.kovidgoyal.net/kitty/keyboard-protocol/>).
//!
//! A program pushes (`CSI > flags u`), pops (`CSI < number u`) and sets (`CSI = flags ; mode u`)
//! the flags its key input is encoded with, and queries them (`CSI ? u`, answered `CSI ? flags u`).
//! The main and alternate screens keep independent stacks. This module owns the state and how
//! each request changes it; parsers recognise the requests and encoders read the current flags.

use serde::{Deserialize, Serialize};

/// Every flag this implementation knows (disambiguate 1, event types 2, alternate keys 4, all
/// keys as escape codes 8, associated text 16; `bmux_keyboard::encode::flags` names them for
/// encoding); others a program asks for are dropped, so a query reports only what input
/// honours.
pub const KNOWN_FLAGS: u8 = 0b1_1111;

/// Entries one screen's stack holds. A push onto a full stack evicts the oldest entry, as the
/// specification requires (bounded, so output cannot grow it without limit).
pub const KEYBOARD_MODE_STACK_CAPACITY: usize = 8;

/// One request a program makes of the flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardModeRequest {
    /// `CSI > flags u`: push `flags` (0 when omitted).
    Push(u8),
    /// `CSI < number u`: pop `number` entries (1 when omitted or 0).
    Pop(u16),
    /// `CSI = flags ; mode u`: change the current entry's flags.
    Set { flags: u8, mode: KeyboardSetMode },
    /// `CSI ? u`: report the current flags.
    Query,
}

/// How `CSI = flags ; mode u` changes the current flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardSetMode {
    /// Mode 1 (the default): the flags become exactly `flags`.
    Replace,
    /// Mode 2: the bits in `flags` are set, the others kept.
    Union,
    /// Mode 3: the bits in `flags` are reset, the others kept.
    Difference,
}

impl KeyboardModeRequest {
    /// The request a CSI sequence with final byte `u` makes, from its private marker
    /// (`intermediates`) and parameter values (an omitted one is 0); `None` for any other
    /// sequence, among them `CSI u` (restore cursor) and unknown set modes.
    #[must_use]
    pub fn from_csi(intermediates: &[u8], values: &[u16]) -> Option<Self> {
        let first = values.first().copied().unwrap_or(0);
        match intermediates {
            b">" if values.len() <= 1 => Some(Self::Push(flags_value(first))),
            b"<" if values.len() <= 1 => Some(Self::Pop(first.max(1))),
            b"=" if values.len() <= 2 => {
                let mode = match values.get(1).copied().unwrap_or(0) {
                    0 | 1 => KeyboardSetMode::Replace,
                    2 => KeyboardSetMode::Union,
                    3 => KeyboardSetMode::Difference,
                    _ => return None,
                };
                Some(Self::Set {
                    flags: flags_value(first),
                    mode,
                })
            }
            b"?" if matches!(values, [] | [0]) => Some(Self::Query),
            _ => None,
        }
    }
}

/// A requested flags value, without the bits this implementation does not know.
fn flags_value(value: u16) -> u8 {
    u8::try_from(value & u16::from(KNOWN_FLAGS)).unwrap_or(0)
}

/// One screen's stack of flags. Empty means no enhancement (flags 0).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "StackWire", into = "StackWire")]
pub struct KeyboardModeStack {
    entries: [u8; KEYBOARD_MODE_STACK_CAPACITY],
    len: u8,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StackWire {
    entries: [u8; KEYBOARD_MODE_STACK_CAPACITY],
    len: u8,
}

impl TryFrom<StackWire> for KeyboardModeStack {
    type Error = &'static str;

    fn try_from(wire: StackWire) -> Result<Self, Self::Error> {
        let len = usize::from(wire.len);
        if len > KEYBOARD_MODE_STACK_CAPACITY {
            return Err("keyboard mode stack exceeds capacity");
        }
        if wire.entries[len..].iter().any(|flags| *flags != 0)
            || wire.entries.iter().any(|flags| flags & !KNOWN_FLAGS != 0)
        {
            return Err("keyboard mode stack has invalid entries");
        }
        Ok(Self {
            entries: wire.entries,
            len: wire.len,
        })
    }
}

impl From<KeyboardModeStack> for StackWire {
    fn from(stack: KeyboardModeStack) -> Self {
        Self {
            entries: stack.entries,
            len: stack.len,
        }
    }
}

impl KeyboardModeStack {
    /// The entries held, the current one last.
    #[must_use]
    pub fn entries(&self) -> &[u8] {
        &self.entries[..usize::from(self.len)]
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    /// The flags key input is encoded with: the top entry's, 0 with none.
    #[must_use]
    pub const fn current(self) -> u8 {
        if self.len == 0 {
            0
        } else {
            self.entries[self.len as usize - 1]
        }
    }

    fn push(&mut self, flags: u8) {
        if usize::from(self.len) == KEYBOARD_MODE_STACK_CAPACITY {
            self.entries.copy_within(1.., 0);
        } else {
            self.len += 1;
        }
        self.entries[usize::from(self.len) - 1] = flags;
    }

    fn pop(&mut self, count: u16) {
        let count = u8::try_from(count).unwrap_or(u8::MAX).min(self.len);
        for _ in 0..count {
            self.len -= 1;
            self.entries[usize::from(self.len)] = 0;
        }
    }

    fn set(&mut self, flags: u8, mode: KeyboardSetMode) {
        // With nothing pushed, setting creates the base entry (popping it resets the flags).
        if self.len == 0 {
            self.len = 1;
        }
        let top = &mut self.entries[usize::from(self.len) - 1];
        *top = match mode {
            KeyboardSetMode::Replace => flags,
            KeyboardSetMode::Union => *top | flags,
            KeyboardSetMode::Difference => *top & !flags,
        };
    }
}

/// The flags of both screens, each its own stack.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyboardModeState {
    #[serde(default)]
    main: KeyboardModeStack,
    #[serde(default)]
    alternate: KeyboardModeStack,
}

impl KeyboardModeState {
    #[must_use]
    pub const fn stack(self, alternate: bool) -> KeyboardModeStack {
        if alternate { self.alternate } else { self.main }
    }

    /// The flags key input to the screen (`alternate` or main) is encoded with.
    #[must_use]
    pub const fn current(self, alternate: bool) -> u8 {
        self.stack(alternate).current()
    }

    /// Whether neither screen holds any entry: the state of a terminal no program asked.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.main.is_empty() && self.alternate.is_empty()
    }

    /// Apply `request` to the stack of the screen that is active (`alternate` or main).
    /// Returns whether the state changed; a query changes nothing (its reply is
    /// [`encode_keyboard_mode_reply`] of [`Self::current`]).
    pub fn apply(&mut self, alternate: bool, request: KeyboardModeRequest) -> bool {
        let before = *self;
        let stack = if alternate {
            &mut self.alternate
        } else {
            &mut self.main
        };
        match request {
            KeyboardModeRequest::Push(flags) => stack.push(flags),
            KeyboardModeRequest::Pop(count) => stack.pop(count),
            KeyboardModeRequest::Set { flags, mode } => stack.set(flags, mode),
            KeyboardModeRequest::Query => {}
        }
        *self != before
    }

    /// The alternate screen is entered: it starts with no flags, as it starts blank, so a
    /// program that left it without popping does not hand its flags to the next one. The main
    /// screen's stack is kept for when it returns.
    pub fn enter_alternate(&mut self) {
        self.alternate = KeyboardModeStack::default();
    }

    /// A full reset (RIS): both screens lose their flags.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Append the reply to `CSI ? u` for `flags`: `CSI ? flags u`.
pub fn encode_keyboard_mode_reply(flags: u8, output: &mut Vec<u8>) {
    output.extend_from_slice(format!("\x1b[?{flags}u").as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(intermediates: &[u8], values: &[u16]) -> KeyboardModeRequest {
        KeyboardModeRequest::from_csi(intermediates, values).expect("a keyboard mode request")
    }

    #[test]
    fn requests_are_recognised_from_their_csi_forms() {
        assert_eq!(request(b">", &[]), KeyboardModeRequest::Push(0));
        assert_eq!(request(b">", &[11]), KeyboardModeRequest::Push(11));
        // Unknown bits are dropped.
        assert_eq!(request(b">", &[0xff]), KeyboardModeRequest::Push(0x1f));
        assert_eq!(request(b"<", &[0]), KeyboardModeRequest::Pop(1));
        assert_eq!(request(b"<", &[3]), KeyboardModeRequest::Pop(3));
        assert_eq!(
            request(b"=", &[5]),
            KeyboardModeRequest::Set {
                flags: 5,
                mode: KeyboardSetMode::Replace
            }
        );
        assert_eq!(
            request(b"=", &[2, 2]),
            KeyboardModeRequest::Set {
                flags: 2,
                mode: KeyboardSetMode::Union
            }
        );
        assert_eq!(
            request(b"=", &[2, 3]),
            KeyboardModeRequest::Set {
                flags: 2,
                mode: KeyboardSetMode::Difference
            }
        );
        assert_eq!(request(b"?", &[0]), KeyboardModeRequest::Query);
        // Restore cursor, unknown set modes and other markers are no requests.
        assert_eq!(KeyboardModeRequest::from_csi(b"", &[0]), None);
        assert_eq!(KeyboardModeRequest::from_csi(b"=", &[1, 4]), None);
        assert_eq!(KeyboardModeRequest::from_csi(b"?", &[1]), None);
        assert_eq!(KeyboardModeRequest::from_csi(b"$", &[1]), None);
    }

    #[test]
    fn push_pop_and_set_follow_the_specification() {
        let mut state = KeyboardModeState::default();
        assert!(state.apply(false, KeyboardModeRequest::Push(1)));
        assert!(state.apply(false, KeyboardModeRequest::Push(3)));
        assert_eq!(state.current(false), 3);
        state.apply(
            false,
            KeyboardModeRequest::Set {
                flags: 8,
                mode: KeyboardSetMode::Union,
            },
        );
        assert_eq!(state.current(false), 11);
        state.apply(
            false,
            KeyboardModeRequest::Set {
                flags: 1,
                mode: KeyboardSetMode::Difference,
            },
        );
        assert_eq!(state.current(false), 10);
        state.apply(
            false,
            KeyboardModeRequest::Set {
                flags: 4,
                mode: KeyboardSetMode::Replace,
            },
        );
        assert_eq!(state.current(false), 4);
        state.apply(false, KeyboardModeRequest::Pop(1));
        assert_eq!(state.current(false), 1);
        // A pop that empties the stack resets all flags; more pops do nothing.
        state.apply(false, KeyboardModeRequest::Pop(5));
        assert_eq!(state.current(false), 0);
        assert!(!state.apply(false, KeyboardModeRequest::Pop(1)));
        // Setting with nothing pushed sets the base entry, which a pop removes.
        state.apply(
            false,
            KeyboardModeRequest::Set {
                flags: 2,
                mode: KeyboardSetMode::Replace,
            },
        );
        assert_eq!(state.current(false), 2);
        state.apply(false, KeyboardModeRequest::Pop(1));
        assert_eq!(state.current(false), 0);
        assert!(!state.apply(false, KeyboardModeRequest::Query));
    }

    #[test]
    fn a_full_stack_evicts_its_oldest_entry() {
        let mut state = KeyboardModeState::default();
        for flags in 1..=u8::try_from(KEYBOARD_MODE_STACK_CAPACITY).unwrap() + 2 {
            state.apply(false, KeyboardModeRequest::Push(flags));
        }
        let stack = state.stack(false);
        assert_eq!(stack.entries().len(), KEYBOARD_MODE_STACK_CAPACITY);
        assert_eq!(stack.entries().first(), Some(&3));
        assert_eq!(stack.current(), 10);
    }

    #[test]
    fn screens_keep_independent_stacks() {
        let mut state = KeyboardModeState::default();
        state.apply(false, KeyboardModeRequest::Push(1));
        state.enter_alternate();
        assert_eq!(state.current(true), 0);
        state.apply(true, KeyboardModeRequest::Push(3));
        assert_eq!(state.current(true), 3);
        assert_eq!(state.current(false), 1);
        // Entering the alternate screen again starts it without flags.
        state.enter_alternate();
        assert_eq!(state.current(true), 0);
        assert_eq!(state.current(false), 1);
        state.reset();
        assert!(state.is_empty());
    }

    #[test]
    fn state_round_trips_and_rejects_invalid_stacks() {
        let mut state = KeyboardModeState::default();
        state.apply(false, KeyboardModeRequest::Push(5));
        state.apply(true, KeyboardModeRequest::Push(2));
        let json = serde_json::to_string(&state).unwrap();
        assert_eq!(
            serde_json::from_str::<KeyboardModeState>(&json).unwrap(),
            state
        );
        let invalid = r#"{"main":{"entries":[1,0,0,0,0,0,0,9],"len":1}}"#;
        assert!(serde_json::from_str::<KeyboardModeState>(invalid).is_err());
        let mut reply = Vec::new();
        encode_keyboard_mode_reply(state.current(false), &mut reply);
        assert_eq!(reply, b"\x1b[?5u");
    }
}
