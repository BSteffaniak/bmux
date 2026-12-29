//! Backend-neutral native input. Text is not a key and composition is never PTY input.
//!
//! Consumers offer key events to the existing BMUX reducer first. Only an unconsumed
//! press/repeat may emit `KeyEvent::text`; an IME commit emits text exactly once.
//! Pointer coordinates remain physical pixels until the committed presentation maps
//! them. This module owns no hit map, focus tree, terminal encoder, or resource model.

/// Native input, independent of window-system types.
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    Key(KeyEvent),
    Ime(ImeEvent),
    PointerMoved {
        position: PhysicalPoint,
    },
    PointerLeft,
    PointerButton {
        button: PointerButton,
        phase: KeyPhase,
        modifiers: Modifiers,
    },
    Scroll {
        delta: ScrollDelta,
        modifiers: Modifiers,
    },
    Focus(bool),
}

/// Physical framebuffer pixels, not logical window pixels or execution cells.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PhysicalPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyPhase {
    Press,
    Repeat,
    Release,
}

/// Modifier snapshot associated with this event, not a later global state.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub super_key: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub physical: PhysicalKey,
    pub logical: LogicalKey,
    /// Where the key is (left or right modifier, numeric keypad).
    pub location: KeyLocation,
    /// The key the layout gives with no modifiers held (`=` for Shift+`=`, which types `+`):
    /// shortcuts that include Shift match it. `None` when the platform cannot say.
    pub unmodified: Option<LogicalKey>,
    pub phase: KeyPhase,
    pub modifiers: Modifiers,
    /// Committed keyboard text. Absent during composition and on release.
    /// Offer the key to bindings first; never also encode its character key.
    pub text: Option<String>,
}

/// Physical position identity, independent of keyboard layout.
/// Codes identify where a key is, not binding syntax: bindings use logical keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalKey {
    Code(KeyCode),
    Unidentified,
}

/// Invoke `$callback!` with every physical key code, so window backends can map their own
/// codes onto [`KeyCode`] by name without restating the list.
#[macro_export]
macro_rules! with_key_codes {
    ($callback:ident) => {
        $callback! {
            Backquote, Backslash, BracketLeft, BracketRight, Comma, Digit0, Digit1, Digit2,
            Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, Equal,
            IntlBackslash, IntlRo, IntlYen, KeyA, KeyB, KeyC, KeyD, KeyE,
            KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM,
            KeyN, KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU,
            KeyV, KeyW, KeyX, KeyY, KeyZ, Minus, Period, Quote,
            Semicolon, Slash, AltLeft, AltRight, Backspace, CapsLock, ContextMenu, ControlLeft,
            ControlRight, Enter, SuperLeft, SuperRight, ShiftLeft, ShiftRight, Space, Tab,
            Convert, KanaMode, Lang1, Lang2, Lang3, Lang4, Lang5, NonConvert,
            Delete, End, Help, Home, Insert, PageDown, PageUp, ArrowDown,
            ArrowLeft, ArrowRight, ArrowUp, NumLock, Numpad0, Numpad1, Numpad2, Numpad3,
            Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9, NumpadAdd, NumpadBackspace,
            NumpadClear, NumpadClearEntry, NumpadComma, NumpadDecimal, NumpadDivide, NumpadEnter, NumpadEqual, NumpadHash,
            NumpadMemoryAdd, NumpadMemoryClear, NumpadMemoryRecall, NumpadMemoryStore, NumpadMemorySubtract, NumpadMultiply, NumpadParenLeft, NumpadParenRight,
            NumpadStar, NumpadSubtract, Escape, Fn, FnLock, PrintScreen, ScrollLock, Pause,
            BrowserBack, BrowserFavorites, BrowserForward, BrowserHome, BrowserRefresh, BrowserSearch, BrowserStop, Eject,
            LaunchApp1, LaunchApp2, LaunchMail, MediaPlayPause, MediaSelect, MediaStop, MediaTrackNext, MediaTrackPrevious,
            Power, Sleep, AudioVolumeDown, AudioVolumeMute, AudioVolumeUp, WakeUp, Meta, Hyper,
            Turbo, Abort, Resume, Suspend, Again, Copy, Cut, Find,
            Open, Paste, Props, Select, Undo, Hiragana, Katakana, F1,
            F2, F3, F4, F5, F6, F7, F8, F9,
            F10, F11, F12, F13, F14, F15, F16, F17,
            F18, F19, F20, F21, F22, F23, F24, F25,
            F26, F27, F28, F29, F30, F31, F32, F33,
            F34, F35,
        }
    };
}

macro_rules! define_key_codes {
    ($($code:ident),* $(,)?) => {
        /// A key's position on the keyboard, independent of layout, named as the W3C UI Events
        /// `code` values name them (`KeyA` is where US layouts put A).
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum KeyCode {
            $($code,)*
        }

        impl KeyCode {
            /// The W3C name of this code (`"KeyA"`), for diagnostics.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$code => stringify!($code),)*
                }
            }
        }
    };
}

with_key_codes!(define_key_codes);

impl KeyCode {
    /// The character this key types on a US (PC-101) layout without modifiers: the "base
    /// layout key" the kitty keyboard protocol reports beside a key from another layout.
    #[must_use]
    pub const fn base_layout_char(self) -> Option<char> {
        Some(match self {
            Self::KeyA => 'a',
            Self::KeyB => 'b',
            Self::KeyC => 'c',
            Self::KeyD => 'd',
            Self::KeyE => 'e',
            Self::KeyF => 'f',
            Self::KeyG => 'g',
            Self::KeyH => 'h',
            Self::KeyI => 'i',
            Self::KeyJ => 'j',
            Self::KeyK => 'k',
            Self::KeyL => 'l',
            Self::KeyM => 'm',
            Self::KeyN => 'n',
            Self::KeyO => 'o',
            Self::KeyP => 'p',
            Self::KeyQ => 'q',
            Self::KeyR => 'r',
            Self::KeyS => 's',
            Self::KeyT => 't',
            Self::KeyU => 'u',
            Self::KeyV => 'v',
            Self::KeyW => 'w',
            Self::KeyX => 'x',
            Self::KeyY => 'y',
            Self::KeyZ => 'z',
            Self::Digit0 => '0',
            Self::Digit1 => '1',
            Self::Digit2 => '2',
            Self::Digit3 => '3',
            Self::Digit4 => '4',
            Self::Digit5 => '5',
            Self::Digit6 => '6',
            Self::Digit7 => '7',
            Self::Digit8 => '8',
            Self::Digit9 => '9',
            Self::Backquote => '`',
            Self::Minus => '-',
            Self::Equal => '=',
            Self::BracketLeft => '[',
            Self::BracketRight => ']',
            Self::Backslash => '\\',
            Self::Semicolon => ';',
            Self::Quote => '\'',
            Self::Comma => ',',
            Self::Period => '.',
            Self::Slash => '/',
            _ => return None,
        })
    }
}

/// Where on the keyboard a key is, for keys that appear more than once (Shift, Control,
/// digits, Enter): the numeric keypad's keys are distinct from the main block's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum KeyLocation {
    #[default]
    Standard,
    Left,
    Right,
    Numpad,
}

/// A media or volume key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaKey {
    Play,
    Pause,
    PlayPause,
    Stop,
    FastForward,
    Rewind,
    TrackNext,
    TrackPrevious,
    Record,
    LowerVolume,
    RaiseVolume,
    MuteVolume,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogicalKey {
    Character(String),
    Named(NamedKey),
    Dead(Option<char>),
    Unidentified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedKey {
    Enter,
    Tab,
    Backspace,
    Delete,
    Escape,
    Space,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Function(u8),
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    Shift,
    Control,
    Alt,
    /// `AltGr` (ISO level 3 shift).
    AltGraph,
    Super,
    Hyper,
    Media(MediaKey),
}

/// Preedit cursor offsets are UTF-8 byte offsets, validated by the adapter.
/// Empty preedit cancels composition; it must not become committed input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImeEvent {
    Enabled,
    Disabled,
    Preedit {
        text: String,
        cursor: Option<(usize, usize)>,
    },
    Commit(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerButton {
    Left,
    Middle,
    Right,
    Back,
    Forward,
    Other(u16),
}

/// Preserve high-resolution scrolling; converting pixels to cells belongs to
/// the committed presentation geometry, not the window backend. Positive values move the
/// content right and down, showing what is further left and up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollDelta {
    Lines { x: f64, y: f64 },
    Pixels { x: f64, y: f64 },
}

impl KeyEvent {
    /// Text fallback after bindings decline this key. Control/Alt/Super chords
    /// use BMUX's existing key encoder rather than platform text translation.
    #[must_use]
    pub fn unhandled_text(&self) -> Option<&str> {
        if self.phase == KeyPhase::Release
            || self.modifiers.control
            || self.modifiers.alt
            || self.modifiers.super_key
            || !matches!(
                self.logical,
                LogicalKey::Character(_) | LogicalKey::Named(NamedKey::Space)
            )
        {
            return None;
        }
        self.text.as_deref().filter(|text| !text.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_and_shortcuts_never_emit_text_fallback() {
        let mut event = KeyEvent {
            physical: PhysicalKey::Code(KeyCode::KeyA),
            location: KeyLocation::Standard,
            unmodified: None,
            logical: LogicalKey::Character("a".into()),
            phase: KeyPhase::Press,
            modifiers: Modifiers::default(),
            text: Some("a".into()),
        };
        assert_eq!(event.unhandled_text(), Some("a"));
        event.phase = KeyPhase::Repeat;
        assert_eq!(event.unhandled_text(), Some("a"));
        event.phase = KeyPhase::Release;
        assert_eq!(event.unhandled_text(), None);
        event.phase = KeyPhase::Press;
        event.modifiers.control = true;
        assert_eq!(event.unhandled_text(), None);
    }

    #[test]
    fn key_codes_are_typed_and_named() {
        assert_eq!(KeyCode::Numpad7.name(), "Numpad7");
        assert_eq!(KeyCode::KeyQ.base_layout_char(), Some('q'));
        assert_eq!(KeyCode::Quote.base_layout_char(), Some('\''));
        assert_eq!(KeyCode::Numpad7.base_layout_char(), None);
    }
}
