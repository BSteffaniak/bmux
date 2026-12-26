//! Input conversion boundaries for terminal and native hosts. Both feed the same
//! attach reducers; neither invents binding, focus, hit-testing, or PTY policy.

use bmux_terminal::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

/// Terminal input normalized for attach UI reducers.
///
/// Coordinates use the same 0-based row/column convention as `bmux_terminal` and the
/// existing attach/status rendering code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalInputEvent {
    Key(TerminalKeyEvent),
    Mouse(TerminalMouseEvent),
    Resize { cols: u16, rows: u16 },
    FocusGained,
    FocusLost,
    Paste(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalKeyEvent {
    pub code: TerminalKeyCode,
    pub kind: TerminalKeyPhase,
    pub modifiers: TerminalModifiers,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalKeyCode {
    Backspace,
    Enter,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Tab,
    BackTab,
    Delete,
    Insert,
    Function(u8),
    Char(char),
    Null,
    Esc,
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    KeypadBegin,
    Media(String),
    Modifier(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalKeyPhase {
    Press,
    Repeat,
    Release,
}

// Keep modifiers as explicit booleans so simulation inputs are independent of
// the terminal event bitflag representation and easy for playbooks to construct.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalModifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub super_key: bool,
    pub hyper: bool,
    pub meta: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalMouseEvent {
    pub phase: TerminalMousePhase,
    pub button: Option<TerminalMouseButton>,
    pub col: u16,
    pub row: u16,
    pub modifiers: TerminalModifiers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalMousePhase {
    Down,
    Up,
    Drag,
    Move,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalMouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalGeometry {
    pub cols: u16,
    pub rows: u16,
}

impl TerminalInputEvent {
    #[must_use]
    pub fn from_terminal_event(event: bmux_terminal::event::Event) -> Option<Self> {
        match event {
            bmux_terminal::event::Event::Key(key) => Some(Self::Key(TerminalKeyEvent::from(key))),
            bmux_terminal::event::Event::Mouse(mouse) => {
                Some(Self::Mouse(TerminalMouseEvent::from(mouse)))
            }
            bmux_terminal::event::Event::Resize(cols, rows) => Some(Self::Resize { cols, rows }),
            bmux_terminal::event::Event::Paste(text) => Some(Self::Paste(text)),
            bmux_terminal::event::Event::FocusGained => Some(Self::FocusGained),
            bmux_terminal::event::Event::FocusLost => Some(Self::FocusLost),
        }
    }
}

impl TerminalKeyEvent {
    #[must_use]
    pub fn to_terminal(&self) -> Option<KeyEvent> {
        let code = self.code.to_terminal()?;
        Some(KeyEvent::new_with_kind(
            code,
            self.modifiers.to_terminal(),
            self.kind.to_terminal(),
        ))
    }
}

impl From<KeyEvent> for TerminalKeyEvent {
    fn from(event: KeyEvent) -> Self {
        Self {
            code: TerminalKeyCode::from(event.code),
            kind: TerminalKeyPhase::from(event.kind),
            modifiers: TerminalModifiers::from(event.modifiers),
        }
    }
}

impl TerminalKeyCode {
    #[must_use]
    pub const fn to_terminal(&self) -> Option<KeyCode> {
        Some(match self {
            Self::Backspace => KeyCode::Backspace,
            Self::Enter => KeyCode::Enter,
            Self::Left => KeyCode::Left,
            Self::Right => KeyCode::Right,
            Self::Up => KeyCode::Up,
            Self::Down => KeyCode::Down,
            Self::Home => KeyCode::Home,
            Self::End => KeyCode::End,
            Self::PageUp => KeyCode::PageUp,
            Self::PageDown => KeyCode::PageDown,
            Self::Tab => KeyCode::Tab,
            Self::BackTab => KeyCode::BackTab,
            Self::Delete => KeyCode::Delete,
            Self::Insert => KeyCode::Insert,
            Self::Function(value) => KeyCode::F(*value),
            Self::Char(value) => KeyCode::Char(*value),
            Self::Null => KeyCode::Null,
            Self::Esc => KeyCode::Esc,
            Self::CapsLock => KeyCode::CapsLock,
            Self::ScrollLock => KeyCode::ScrollLock,
            Self::NumLock => KeyCode::NumLock,
            Self::PrintScreen => KeyCode::PrintScreen,
            Self::Pause => KeyCode::Pause,
            Self::Menu => KeyCode::Menu,
            Self::KeypadBegin => KeyCode::KeypadBegin,
            Self::Media(_) | Self::Modifier(_) => return None,
        })
    }
}

impl From<KeyCode> for TerminalKeyCode {
    fn from(code: KeyCode) -> Self {
        match code {
            KeyCode::Backspace => Self::Backspace,
            KeyCode::Enter => Self::Enter,
            KeyCode::Left => Self::Left,
            KeyCode::Right => Self::Right,
            KeyCode::Up => Self::Up,
            KeyCode::Down => Self::Down,
            KeyCode::Home => Self::Home,
            KeyCode::End => Self::End,
            KeyCode::PageUp => Self::PageUp,
            KeyCode::PageDown => Self::PageDown,
            KeyCode::Tab => Self::Tab,
            KeyCode::BackTab => Self::BackTab,
            KeyCode::Delete => Self::Delete,
            KeyCode::Insert => Self::Insert,
            KeyCode::F(index) => Self::Function(index),
            KeyCode::Char(value) => Self::Char(value),
            KeyCode::Null => Self::Null,
            KeyCode::Esc => Self::Esc,
            KeyCode::CapsLock => Self::CapsLock,
            KeyCode::ScrollLock => Self::ScrollLock,
            KeyCode::NumLock => Self::NumLock,
            KeyCode::PrintScreen => Self::PrintScreen,
            KeyCode::Pause => Self::Pause,
            KeyCode::Menu => Self::Menu,
            KeyCode::KeypadBegin => Self::KeypadBegin,
            KeyCode::Media(value) => Self::Media(format!("{value:?}")),
            KeyCode::Modifier(value) => Self::Modifier(format!("{value:?}")),
        }
    }
}

impl TerminalKeyPhase {
    #[must_use]
    pub const fn to_terminal(self) -> KeyEventKind {
        match self {
            Self::Press => KeyEventKind::Press,
            Self::Repeat => KeyEventKind::Repeat,
            Self::Release => KeyEventKind::Release,
        }
    }
}

impl From<KeyEventKind> for TerminalKeyPhase {
    fn from(kind: KeyEventKind) -> Self {
        match kind {
            KeyEventKind::Press => Self::Press,
            KeyEventKind::Repeat => Self::Repeat,
            KeyEventKind::Release => Self::Release,
        }
    }
}

impl TerminalMouseEvent {
    #[must_use]
    pub fn to_terminal(self) -> Option<MouseEvent> {
        let kind = match self.phase {
            TerminalMousePhase::Down => MouseEventKind::Down(self.button?.to_terminal()),
            TerminalMousePhase::Up => MouseEventKind::Up(self.button?.to_terminal()),
            TerminalMousePhase::Drag => MouseEventKind::Drag(self.button?.to_terminal()),
            TerminalMousePhase::Move => MouseEventKind::Moved,
            TerminalMousePhase::ScrollUp => MouseEventKind::ScrollUp,
            TerminalMousePhase::ScrollDown => MouseEventKind::ScrollDown,
            TerminalMousePhase::ScrollLeft => MouseEventKind::ScrollLeft,
            TerminalMousePhase::ScrollRight => MouseEventKind::ScrollRight,
        };
        Some(MouseEvent {
            kind,
            column: self.col,
            row: self.row,
            modifiers: self.modifiers.to_terminal(),
        })
    }
}

impl From<MouseEvent> for TerminalMouseEvent {
    fn from(event: MouseEvent) -> Self {
        let (phase, button) = match event.kind {
            MouseEventKind::Down(button) => (TerminalMousePhase::Down, Some(button.into())),
            MouseEventKind::Up(button) => (TerminalMousePhase::Up, Some(button.into())),
            MouseEventKind::Drag(button) => (TerminalMousePhase::Drag, Some(button.into())),
            MouseEventKind::Moved => (TerminalMousePhase::Move, None),
            MouseEventKind::ScrollUp => (TerminalMousePhase::ScrollUp, None),
            MouseEventKind::ScrollDown => (TerminalMousePhase::ScrollDown, None),
            MouseEventKind::ScrollLeft => (TerminalMousePhase::ScrollLeft, None),
            MouseEventKind::ScrollRight => (TerminalMousePhase::ScrollRight, None),
        };
        Self {
            phase,
            button,
            col: event.column,
            row: event.row,
            modifiers: TerminalModifiers::from(event.modifiers),
        }
    }
}

impl TerminalMouseButton {
    #[must_use]
    pub const fn to_terminal(self) -> MouseButton {
        match self {
            Self::Left => MouseButton::Left,
            Self::Right => MouseButton::Right,
            Self::Middle => MouseButton::Middle,
        }
    }
}

impl From<MouseButton> for TerminalMouseButton {
    fn from(button: MouseButton) -> Self {
        match button {
            MouseButton::Left => Self::Left,
            MouseButton::Right => Self::Right,
            MouseButton::Middle => Self::Middle,
        }
    }
}

impl TerminalModifiers {
    #[must_use]
    pub const fn to_terminal(self) -> KeyModifiers {
        let mut modifiers = KeyModifiers::empty();
        if self.shift {
            modifiers.insert(KeyModifiers::SHIFT);
        }
        if self.control {
            modifiers.insert(KeyModifiers::CONTROL);
        }
        if self.alt {
            modifiers.insert(KeyModifiers::ALT);
        }
        if self.super_key {
            modifiers.insert(KeyModifiers::SUPER);
        }
        if self.hyper {
            modifiers.insert(KeyModifiers::HYPER);
        }
        if self.meta {
            modifiers.insert(KeyModifiers::META);
        }
        modifiers
    }
}

impl From<KeyModifiers> for TerminalModifiers {
    fn from(modifiers: KeyModifiers) -> Self {
        Self {
            shift: modifiers.contains(KeyModifiers::SHIFT),
            control: modifiers.contains(KeyModifiers::CONTROL),
            alt: modifiers.contains(KeyModifiers::ALT),
            super_key: modifiers.contains(KeyModifiers::SUPER),
            hyper: modifiers.contains(KeyModifiers::HYPER),
            meta: modifiers.contains(KeyModifiers::META),
        }
    }
}

/// Convert native logical keys for the existing attach binding/UI reducer.
/// Physical positions are deliberately not substituted for layout-aware keys.
/// Multi-scalar characters and dead keys remain text/composition, never a
/// guessed first character. Text fallback is a separate, post-binding decision.
#[must_use]
pub fn native_key_event(key: &bmux_frontend_runtime::input::KeyEvent) -> Option<TerminalKeyEvent> {
    use bmux_frontend_runtime::input::{KeyPhase, LogicalKey, NamedKey};
    let code = match &key.logical {
        LogicalKey::Character(text) => {
            let mut chars = text.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            TerminalKeyCode::Char(ch)
        }
        LogicalKey::Named(named) => match named {
            NamedKey::Enter => TerminalKeyCode::Enter,
            NamedKey::Tab if key.modifiers.shift => TerminalKeyCode::BackTab,
            NamedKey::Tab => TerminalKeyCode::Tab,
            NamedKey::Backspace => TerminalKeyCode::Backspace,
            NamedKey::Delete => TerminalKeyCode::Delete,
            NamedKey::Escape => TerminalKeyCode::Esc,
            NamedKey::Space => TerminalKeyCode::Char(' '),
            NamedKey::Up => TerminalKeyCode::Up,
            NamedKey::Down => TerminalKeyCode::Down,
            NamedKey::Left => TerminalKeyCode::Left,
            NamedKey::Right => TerminalKeyCode::Right,
            NamedKey::Home => TerminalKeyCode::Home,
            NamedKey::End => TerminalKeyCode::End,
            NamedKey::PageUp => TerminalKeyCode::PageUp,
            NamedKey::PageDown => TerminalKeyCode::PageDown,
            NamedKey::Insert => TerminalKeyCode::Insert,
            NamedKey::Function(n) => TerminalKeyCode::Function(*n),
            NamedKey::CapsLock => TerminalKeyCode::CapsLock,
            NamedKey::ScrollLock => TerminalKeyCode::ScrollLock,
            NamedKey::NumLock => TerminalKeyCode::NumLock,
            NamedKey::PrintScreen => TerminalKeyCode::PrintScreen,
            NamedKey::Pause => TerminalKeyCode::Pause,
            NamedKey::Menu => TerminalKeyCode::Menu,
            NamedKey::Shift
            | NamedKey::Control
            | NamedKey::Alt
            | NamedKey::AltGraph
            | NamedKey::Super
            | NamedKey::Hyper
            | NamedKey::Media(_) => return None,
        },
        LogicalKey::Dead(_) | LogicalKey::Unidentified => return None,
    };
    Some(TerminalKeyEvent {
        code,
        kind: match key.phase {
            KeyPhase::Press => TerminalKeyPhase::Press,
            KeyPhase::Repeat => TerminalKeyPhase::Repeat,
            KeyPhase::Release => TerminalKeyPhase::Release,
        },
        modifiers: TerminalModifiers {
            shift: key.modifiers.shift,
            control: key.modifiers.control,
            alt: key.modifiers.alt,
            super_key: key.modifiers.super_key,
            hyper: false,
            meta: false,
        },
    })
}

/// A native key as the terminal key event the attach reducer takes, keeping what a terminal
/// would report beyond the key: that it is on the keypad, which side a modifier is on, and
/// media keys. Keys with no terminal code (dead keys, multi-character text) are `None`.
#[must_use]
pub fn native_terminal_key(
    key: &bmux_frontend_runtime::input::KeyEvent,
) -> Option<bmux_terminal::event::KeyEvent> {
    use bmux_frontend_runtime::input::{KeyLocation, LogicalKey, MediaKey, NamedKey, PhysicalKey};
    use bmux_terminal::event::{KeyEventState, MediaKeyCode, ModifierKeyCode};
    let right = key.location == KeyLocation::Right;
    let side = |left, right_key| if right { right_key } else { left };
    let code = match &key.logical {
        LogicalKey::Named(NamedKey::Shift) => KeyCode::Modifier(side(
            ModifierKeyCode::LeftShift,
            ModifierKeyCode::RightShift,
        )),
        LogicalKey::Named(NamedKey::Control) => KeyCode::Modifier(side(
            ModifierKeyCode::LeftControl,
            ModifierKeyCode::RightControl,
        )),
        LogicalKey::Named(NamedKey::Alt) => {
            KeyCode::Modifier(side(ModifierKeyCode::LeftAlt, ModifierKeyCode::RightAlt))
        }
        LogicalKey::Named(NamedKey::Super) => KeyCode::Modifier(side(
            ModifierKeyCode::LeftSuper,
            ModifierKeyCode::RightSuper,
        )),
        LogicalKey::Named(NamedKey::Hyper) => KeyCode::Modifier(side(
            ModifierKeyCode::LeftHyper,
            ModifierKeyCode::RightHyper,
        )),
        LogicalKey::Named(NamedKey::AltGraph) => KeyCode::Modifier(ModifierKeyCode::IsoLevel3Shift),
        LogicalKey::Named(NamedKey::Media(media)) => KeyCode::Media(match media {
            MediaKey::Play => MediaKeyCode::Play,
            MediaKey::Pause => MediaKeyCode::Pause,
            MediaKey::PlayPause => MediaKeyCode::PlayPause,
            MediaKey::Stop => MediaKeyCode::Stop,
            MediaKey::FastForward => MediaKeyCode::FastForward,
            MediaKey::Rewind => MediaKeyCode::Rewind,
            MediaKey::TrackNext => MediaKeyCode::TrackNext,
            MediaKey::TrackPrevious => MediaKeyCode::TrackPrevious,
            MediaKey::Record => MediaKeyCode::Record,
            MediaKey::LowerVolume => MediaKeyCode::LowerVolume,
            MediaKey::RaiseVolume => MediaKeyCode::RaiseVolume,
            MediaKey::MuteVolume => MediaKeyCode::MuteVolume,
        }),
        _ => {
            let mut event = native_key_event(key)?.to_terminal()?;
            if key.location == KeyLocation::Numpad {
                event.state = KeyEventState::KEYPAD;
            }
            let character = |key: &LogicalKey| match key {
                LogicalKey::Character(text) => {
                    let mut characters = text.chars();
                    characters.next().filter(|_| characters.next().is_none())
                }
                _ => None,
            };
            event.alternates = bmux_terminal::event::KeyAlternates {
                unshifted: key.unmodified.as_ref().and_then(character),
                base_layout: match key.physical {
                    PhysicalKey::Code(code) => code.base_layout_char(),
                    PhysicalKey::Unidentified => None,
                },
                shift: key.modifiers.shift,
            };
            return Some(event);
        }
    };
    let phase = match key.phase {
        bmux_frontend_runtime::input::KeyPhase::Press => TerminalKeyPhase::Press,
        bmux_frontend_runtime::input::KeyPhase::Repeat => TerminalKeyPhase::Repeat,
        bmux_frontend_runtime::input::KeyPhase::Release => TerminalKeyPhase::Release,
    };
    Some(KeyEvent {
        code,
        modifiers: TerminalModifiers {
            shift: key.modifiers.shift,
            control: key.modifiers.control,
            alt: key.modifiers.alt,
            super_key: key.modifiers.super_key,
            hyper: false,
            meta: false,
        }
        .to_terminal(),
        kind: phase.to_terminal(),
        state: KeyEventState::NONE,
        alternates: bmux_terminal::event::KeyAlternates::default(),
    })
}

impl TerminalKeyEvent {
    /// Native binding conversion without a terminal transport round trip.
    #[must_use]
    pub fn from_native(key: &bmux_frontend_runtime::input::KeyEvent) -> Option<Self> {
        native_key_event(key)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        TerminalInputEvent, TerminalModifiers, TerminalMouseButton, TerminalMouseEvent,
        TerminalMousePhase,
    };
    use bmux_terminal::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    #[test]
    fn native_keys_preserve_cli_binding_semantics_without_text_conversion() {
        use bmux_frontend_runtime::input::{
            KeyEvent as NativeKey, KeyPhase, LogicalKey, Modifiers, NamedKey, PhysicalKey,
        };
        let mut key = NativeKey {
            physical: PhysicalKey::Code(bmux_frontend_runtime::input::KeyCode::KeyQ),
            location: bmux_frontend_runtime::input::KeyLocation::Standard,
            unmodified: None,
            logical: LogicalKey::Character("A".into()),
            phase: KeyPhase::Repeat,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            text: Some("A".into()),
        };
        let converted = super::native_key_event(&key).expect("logical character");
        assert_eq!(converted.code, super::TerminalKeyCode::Char('A'));
        assert_eq!(converted.kind, super::TerminalKeyPhase::Repeat);
        assert!(converted.modifiers.shift);
        key.logical = LogicalKey::Named(NamedKey::Tab);
        key.phase = KeyPhase::Release;
        let converted = super::TerminalKeyEvent::from_native(&key).expect("tab");
        assert_eq!(converted.code, super::TerminalKeyCode::BackTab);
        assert_eq!(converted.kind, super::TerminalKeyPhase::Release);
        key.logical = LogicalKey::Character("éあ".into());
        assert!(super::native_key_event(&key).is_none());
        key.logical = LogicalKey::Dead(Some('´'));
        assert!(super::native_key_event(&key).is_none());
    }

    /// Native keys keep what a terminal reports beyond the key: keypad keys are keypad keys,
    /// modifiers alone name their side, media keys are media keys.
    #[test]
    fn native_keys_keep_keypad_side_and_media() {
        use bmux_frontend_runtime::input::{
            KeyCode as NativeCode, KeyEvent as NativeKey, KeyLocation, KeyPhase, LogicalKey,
            MediaKey, Modifiers, NamedKey, PhysicalKey,
        };
        use bmux_terminal::event::{KeyCode, KeyEventState, MediaKeyCode, ModifierKeyCode};
        let key = |logical, location| NativeKey {
            physical: PhysicalKey::Code(NativeCode::Numpad1),
            location,
            unmodified: None,
            logical,
            phase: KeyPhase::Press,
            modifiers: Modifiers::default(),
            text: None,
        };
        let keypad = super::native_terminal_key(&key(
            LogicalKey::Character("1".into()),
            KeyLocation::Numpad,
        ))
        .unwrap();
        assert_eq!(keypad.code, KeyCode::Char('1'));
        assert!(keypad.state.contains(KeyEventState::KEYPAD));
        let main = super::native_terminal_key(&key(
            LogicalKey::Character("1".into()),
            KeyLocation::Standard,
        ))
        .unwrap();
        assert!(!main.state.contains(KeyEventState::KEYPAD));
        let right_shift = super::native_terminal_key(&key(
            LogicalKey::Named(NamedKey::Shift),
            KeyLocation::Right,
        ))
        .unwrap();
        assert_eq!(
            right_shift.code,
            KeyCode::Modifier(ModifierKeyCode::RightShift)
        );
        let left_control = super::native_terminal_key(&key(
            LogicalKey::Named(NamedKey::Control),
            KeyLocation::Left,
        ))
        .unwrap();
        assert_eq!(
            left_control.code,
            KeyCode::Modifier(ModifierKeyCode::LeftControl)
        );
        let play = super::native_terminal_key(&key(
            LogicalKey::Named(NamedKey::Media(MediaKey::PlayPause)),
            KeyLocation::Standard,
        ))
        .unwrap();
        assert_eq!(play.code, KeyCode::Media(MediaKeyCode::PlayPause));
        // The key is also known by what it types unshifted and on a US keyboard.
        let underscore = super::native_terminal_key(&NativeKey {
            physical: PhysicalKey::Code(NativeCode::Minus),
            unmodified: Some(LogicalKey::Character("-".into())),
            modifiers: Modifiers {
                control: true,
                shift: true,
                ..Modifiers::default()
            },
            ..key(LogicalKey::Character("_".into()), KeyLocation::Standard)
        })
        .unwrap();
        assert_eq!(underscore.code, KeyCode::Char('_'));
        assert_eq!(
            underscore.alternates,
            bmux_terminal::event::KeyAlternates {
                unshifted: Some('-'),
                base_layout: Some('-'),
                shift: true,
            }
        );
        // Bindings never see a lone modifier as a key.
        assert!(
            super::native_key_event(&key(LogicalKey::Named(NamedKey::Shift), KeyLocation::Left))
                .is_none()
        );
    }

    /// What a native key press does with `keymap`, as in the attach loop.
    fn press_native_key(
        keymap: crate::input::Keymap,
        logical: bmux_frontend_runtime::input::LogicalKey,
        modifiers: bmux_frontend_runtime::input::Modifiers,
    ) -> Vec<crate::runtime::attach::state::AttachEventAction> {
        let key = super::native_terminal_key(&bmux_frontend_runtime::input::KeyEvent {
            physical: bmux_frontend_runtime::input::PhysicalKey::Unidentified,
            location: bmux_frontend_runtime::input::KeyLocation::Standard,
            unmodified: None,
            logical,
            phase: bmux_frontend_runtime::input::KeyPhase::Press,
            modifiers,
            text: None,
        })
        .expect("the key has a terminal event");
        let mut processor = crate::input::InputProcessor::new(keymap, false);
        super::super::runtime::attach_key_event_actions(
            &key,
            &mut processor,
            crate::runtime::attach::state::AttachUiMode::Normal,
        )
        .expect("actions")
    }

    /// A key is bound whatever bytes it would send a pane: F21 sends none.
    #[test]
    fn native_function_keys_reach_global_bindings() {
        use crate::runtime::attach::state::AttachEventAction;
        use bmux_frontend_runtime::input::{LogicalKey, Modifiers, NamedKey};
        for number in [8, 1, 5, 12, 13, 21] {
            let mut config = bmux_config::BmuxConfig::default();
            config.keybindings.global.insert(
                format!("f{number}"),
                "plugin:bmux.tabs:goto-tab 1".to_string(),
            );
            let actions = press_native_key(
                super::super::runtime::attach_keymap_from_config(&config),
                LogicalKey::Named(NamedKey::Function(number)),
                Modifiers::default(),
            );
            assert!(
                matches!(
                    actions.as_slice(),
                    [AttachEventAction::PluginCommand { command_name, .. }]
                        if command_name == "goto-tab"
                ),
                "f{number}: {} actions, none of them the binding's",
                actions.len()
            );
        }
    }

    #[test]
    fn native_unbound_keys_send_a_pane_xterms_bytes() {
        use crate::runtime::attach::state::AttachEventAction;
        use bmux_frontend_runtime::input::{LogicalKey, Modifiers, NamedKey};
        let none = Modifiers::default();
        let control = Modifiers {
            control: true,
            ..none
        };
        let alt = Modifiers { alt: true, ..none };
        let shift = Modifiers {
            shift: true,
            ..none
        };
        // The default keymap binds some of these keys (Ctrl+Left, Alt+Up).
        let unbound = || {
            let none = std::collections::BTreeMap::new();
            crate::input::Keymap::from_parts("ctrl+a", None, &none, &none).expect("a keymap")
        };
        for (logical, modifiers, expected) in [
            (LogicalKey::Named(NamedKey::Function(5)), none, "\x1b[15~"),
            (
                LogicalKey::Named(NamedKey::Function(5)),
                shift,
                "\x1b[15;2~",
            ),
            (LogicalKey::Named(NamedKey::Left), control, "\x1b[1;5D"),
            (LogicalKey::Named(NamedKey::Up), alt, "\x1b[1;3A"),
            (LogicalKey::Named(NamedKey::Delete), control, "\x1b[3;5~"),
            (LogicalKey::Named(NamedKey::Space), control, "\0"),
            (LogicalKey::Character("\\".into()), control, "\x1c"),
            (LogicalKey::Character("/".into()), control, "\x1f"),
        ] {
            let actions = press_native_key(unbound(), logical.clone(), modifiers);
            assert!(
                matches!(
                    actions.as_slice(),
                    [AttachEventAction::Send(bytes)] if bytes == expected.as_bytes()
                ),
                "{logical:?} with {modifiers:?} does not send {expected:?}"
            );
        }
    }

    #[test]
    fn native_super_control_alt_are_not_lost() {
        use bmux_frontend_runtime::input::{
            KeyEvent as NativeKey, KeyPhase, LogicalKey, Modifiers, NamedKey, PhysicalKey,
        };
        let key = NativeKey {
            physical: PhysicalKey::Unidentified,
            location: bmux_frontend_runtime::input::KeyLocation::Standard,
            unmodified: None,
            logical: LogicalKey::Named(NamedKey::Left),
            phase: KeyPhase::Press,
            text: None,
            modifiers: Modifiers {
                control: true,
                alt: true,
                super_key: true,
                shift: false,
            },
        };
        let converted = super::TerminalKeyEvent::from_native(&key).expect("arrow");
        assert!(converted.modifiers.control);
        assert!(converted.modifiers.alt);
        assert!(converted.modifiers.super_key);
        assert!(!converted.modifiers.hyper);
        assert!(!converted.modifiers.meta);
    }

    #[test]
    fn maps_terminal_mouse_down() {
        let event = TerminalMouseEvent::from(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: 9,
            modifiers: KeyModifiers::SHIFT | KeyModifiers::CONTROL,
        });

        assert_eq!(
            event,
            TerminalMouseEvent {
                phase: TerminalMousePhase::Down,
                button: Some(TerminalMouseButton::Left),
                col: 4,
                row: 9,
                modifiers: TerminalModifiers {
                    shift: true,
                    control: true,
                    alt: false,
                    super_key: false,
                    hyper: false,
                    meta: false,
                },
            }
        );
    }

    #[test]
    fn maps_terminal_mouse_up_and_drag() {
        let up = TerminalMouseEvent::from(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Right),
            column: 5,
            row: 7,
            modifiers: KeyModifiers::empty(),
        });
        assert_eq!(up.phase, TerminalMousePhase::Up);
        assert_eq!(up.button, Some(TerminalMouseButton::Right));

        let drag = TerminalMouseEvent::from(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Middle),
            column: 9,
            row: 3,
            modifiers: KeyModifiers::empty(),
        });
        assert_eq!(drag.phase, TerminalMousePhase::Drag);
        assert_eq!(drag.button, Some(TerminalMouseButton::Middle));
    }

    #[test]
    fn maps_terminal_mouse_motion_and_scroll() {
        let moved = TerminalMouseEvent::from(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 8,
            row: 2,
            modifiers: KeyModifiers::empty(),
        });
        assert_eq!(moved.phase, TerminalMousePhase::Move);
        assert_eq!(moved.button, None);

        let scroll = TerminalMouseEvent::from(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 8,
            row: 2,
            modifiers: KeyModifiers::ALT,
        });
        assert_eq!(scroll.phase, TerminalMousePhase::ScrollDown);
        assert!(scroll.modifiers.alt);
    }

    #[test]
    fn maps_terminal_paste_as_semantic_event() {
        assert_eq!(
            TerminalInputEvent::from_terminal_event(Event::Paste("hello\nworld".to_string())),
            Some(TerminalInputEvent::Paste("hello\nworld".to_string()))
        );
    }

    #[test]
    fn maps_terminal_event_resize() {
        assert_eq!(
            TerminalInputEvent::from_terminal_event(Event::Resize(120, 30)),
            Some(TerminalInputEvent::Resize {
                cols: 120,
                rows: 30
            })
        );
    }
}
