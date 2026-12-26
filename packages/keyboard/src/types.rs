//! Canonical key types for bmux.

/// A key code identifying a specific key on the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum KeyCode {
    /// A character key.
    ///
    /// A shifted ASCII letter has two spellings, distinguished by case: see
    /// [`KeyStroke::typed`] (the text the key types, which TUI input events
    /// use) and [`KeyStroke::binding`] (lowercase with Shift, which key
    /// binding tables and protocol encoders use).
    Char(char),
    /// Enter / Return.
    Enter,
    /// Tab.
    Tab,
    /// Backspace.
    Backspace,
    /// Delete.
    Delete,
    /// Escape.
    Escape,
    /// Space bar.
    Space,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Insert.
    Insert,
    /// Function key (F1 through F12+).
    F(u8),
}

/// Modifier flags for a key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
#[allow(clippy::struct_excessive_bools)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub hyper: bool,
    pub meta: bool,
}

impl Modifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: false,
        hyper: false,
        meta: false,
    };

    /// Returns true if no modifiers are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.ctrl && !self.alt && !self.shift && !self.super_key && !self.hyper && !self.meta
    }

    /// The modifier parameter of xterm and kitty key sequences: 1 plus 1 for Shift, 2 for Alt,
    /// 4 for Ctrl, 8 for Super, 16 for Hyper and 32 for Meta.
    #[must_use]
    pub const fn param(self) -> u8 {
        1 + self.shift as u8
            + 2 * self.alt as u8
            + 4 * self.ctrl as u8
            + 8 * self.super_key as u8
            + 16 * self.hyper as u8
            + 32 * self.meta as u8
    }
}

/// Kind of keyboard event reported by the Kitty keyboard protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum KeyEventKind {
    /// Initial key depression (also the default for legacy input).
    #[default]
    Press,
    /// Auto-repeat while a key is held.
    Repeat,
    /// Key release, not another typing action.
    Release,
}

/// A key stroke: a key code combined with modifier flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct KeyStroke {
    pub key: KeyCode,
    pub modifiers: Modifiers,
}

impl KeyStroke {
    /// Create a key stroke with no modifiers.
    #[must_use]
    pub const fn simple(key: KeyCode) -> Self {
        Self {
            key,
            modifiers: Modifiers::NONE,
        }
    }

    /// Create a key stroke with the given modifier flags.
    #[must_use]
    pub const fn with_modifiers(key: KeyCode, modifiers: Modifiers) -> Self {
        Self { key, modifiers }
    }

    /// This stroke in typed notation: a shifted ASCII letter is the uppercase
    /// letter it types, with Shift kept (Shift+J is `Char('J')` + Shift).
    ///
    /// Every other stroke, including an uppercase letter without Shift (as a
    /// caps-locked key may report), is returned unchanged. TUI input events
    /// use this notation, so applications match the text a key types.
    #[must_use]
    pub const fn typed(mut self) -> Self {
        if let KeyCode::Char(ch) = self.key
            && self.modifiers.shift
            && ch.is_ascii_lowercase()
        {
            self.key = KeyCode::Char(ch.to_ascii_uppercase());
        }
        self
    }

    /// This stroke in binding notation: an uppercase ASCII letter is the
    /// lowercase letter with Shift held (`Char('J')` becomes `Char('j')` +
    /// Shift), the form [`crate::parse_key_stroke`] gives `shift+j`.
    ///
    /// Key binding tables compare strokes in this notation, so a binding
    /// matches a stroke whichever notation the stroke arrived in.
    #[must_use]
    pub const fn binding(mut self) -> Self {
        if let KeyCode::Char(ch) = self.key
            && ch.is_ascii_uppercase()
        {
            self.key = KeyCode::Char(ch.to_ascii_lowercase());
            self.modifiers.shift = true;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_empty_returns_true_for_none() {
        assert!(Modifiers::NONE.is_empty());
    }

    #[test]
    fn is_empty_returns_false_when_ctrl_set() {
        let m = Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        };
        assert!(!m.is_empty());
    }

    const SHIFT: Modifiers = Modifiers {
        shift: true,
        ..Modifiers::NONE
    };
    const CTRL_SHIFT: Modifiers = Modifiers {
        ctrl: true,
        shift: true,
        ..Modifiers::NONE
    };

    #[test]
    fn typed_and_binding_notations_convert_shifted_letters() {
        let typed = KeyStroke::with_modifiers(KeyCode::Char('J'), SHIFT);
        let binding = KeyStroke::with_modifiers(KeyCode::Char('j'), SHIFT);
        assert_eq!(binding.typed(), typed);
        assert_eq!(typed.typed(), typed);
        assert_eq!(typed.binding(), binding);
        assert_eq!(binding.binding(), binding);
        let ctrl_typed = KeyStroke::with_modifiers(KeyCode::Char('K'), CTRL_SHIFT);
        let ctrl_binding = KeyStroke::with_modifiers(KeyCode::Char('k'), CTRL_SHIFT);
        assert_eq!(ctrl_binding.typed(), ctrl_typed);
        assert_eq!(ctrl_typed.binding(), ctrl_binding);
        // An uppercase letter without Shift types itself; bindings read it as Shift.
        let caps = KeyStroke::simple(KeyCode::Char('J'));
        assert_eq!(caps.typed(), caps);
        assert_eq!(caps.binding(), binding);
        // Unshifted letters and other keys are the same in both notations.
        for stroke in [
            KeyStroke::simple(KeyCode::Char('j')),
            KeyStroke::with_modifiers(KeyCode::Char('1'), SHIFT),
            KeyStroke::with_modifiers(KeyCode::Char('é'), SHIFT),
            KeyStroke::with_modifiers(KeyCode::Tab, SHIFT),
        ] {
            assert_eq!(stroke.typed(), stroke);
            assert_eq!(stroke.binding(), stroke);
        }
    }

    #[test]
    fn simple_keystroke_has_no_modifiers() {
        let ks = KeyStroke::simple(KeyCode::Enter);
        assert!(ks.modifiers.is_empty());
    }
}
