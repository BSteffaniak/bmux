//! Shortcuts the window keeps for itself: fullscreen, maximize and another window.
//!
//! They are matched before keys reach the attachment, so a program in a pane never sees
//! them; a matched key's repeats and release are consumed with it. Shortcuts are written as
//! BMUX bindings are (`ctrl+shift+f11`), configured in `[bterm.keyboard]`.

use crate::configuration::KeyboardConfiguration;
use bmux_error::{Result, bail, ensure};
use bterm_native_platform::input::{
    InputEvent, KeyPhase, LogicalKey, Modifiers, NamedKey, PhysicalKey,
};

/// What a window shortcut does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    ToggleFullscreen,
    ToggleMaximized,
    /// Another window, which asks what to open.
    NewWindow,
}

/// One parsed shortcut: exact modifiers and a key.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shortcut {
    modifiers: Modifiers,
    key: ShortcutKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ShortcutKey {
    Function(u8),
    Character(String),
    Enter,
}

/// Parse `ctrl+shift+f11`, `super+ctrl+f`, `alt+enter`.
fn parse(text: &str) -> Result<Shortcut> {
    let mut modifiers = Modifiers::default();
    let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
    let key = parts.pop().filter(|key| !key.is_empty());
    let Some(key) = key else {
        bail!("window shortcut '{text}' names no key");
    };
    for part in parts {
        let flag = match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => &mut modifiers.control,
            "shift" => &mut modifiers.shift,
            "alt" | "option" => &mut modifiers.alt,
            "super" | "cmd" | "command" | "meta" => &mut modifiers.super_key,
            other => bail!("window shortcut '{text}' has unknown modifier '{other}'"),
        };
        ensure!(!*flag, "window shortcut '{text}' repeats a modifier");
        *flag = true;
    }
    let lower = key.to_ascii_lowercase();
    let key = if lower == "enter" || lower == "return" {
        ShortcutKey::Enter
    } else if let Some(number) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
        ensure!(
            (1..=35).contains(&number),
            "window shortcut '{text}' names no function key"
        );
        ShortcutKey::Function(number)
    } else if key.chars().count() == 1 {
        ShortcutKey::Character(lower)
    } else {
        bail!("window shortcut '{text}' names an unknown key '{key}'");
    };
    Ok(Shortcut { modifiers, key })
}

impl Shortcut {
    fn matches(
        &self,
        logical: &LogicalKey,
        unmodified: Option<&LogicalKey>,
        modifiers: Modifiers,
    ) -> bool {
        if modifiers != self.modifiers {
            return false;
        }
        let named = |key: &LogicalKey| match (&self.key, key) {
            (ShortcutKey::Function(number), LogicalKey::Named(NamedKey::Function(pressed))) => {
                number == pressed
            }
            (ShortcutKey::Enter, LogicalKey::Named(NamedKey::Enter)) => true,
            (ShortcutKey::Character(character), LogicalKey::Character(text)) => {
                text.eq_ignore_ascii_case(character)
            }
            _ => false,
        };
        named(logical) || unmodified.is_some_and(named)
    }
}

/// The window's shortcuts and the keys they hold.
#[derive(Debug, Default)]
pub struct WindowShortcuts {
    shortcuts: Vec<(Shortcut, WindowAction)>,
    held: Vec<PhysicalKey>,
}

impl WindowShortcuts {
    /// Parse the shortcuts of `keyboard`.
    ///
    /// # Errors
    /// A shortcut does not parse.
    pub fn new(keyboard: &KeyboardConfiguration) -> Result<Self> {
        let mut shortcuts = Vec::new();
        for (texts, action) in [
            (&keyboard.toggle_fullscreen, WindowAction::ToggleFullscreen),
            (&keyboard.toggle_maximized, WindowAction::ToggleMaximized),
            (&keyboard.new_window, WindowAction::NewWindow),
        ] {
            for text in texts {
                shortcuts.push((parse(text)?, action));
            }
        }
        Ok(Self {
            shortcuts,
            held: Vec::new(),
        })
    }

    /// Validate shortcuts without keeping them.
    ///
    /// # Errors
    /// A shortcut does not parse.
    pub fn validate(keyboard: &KeyboardConfiguration) -> Result<()> {
        Self::new(keyboard).map(drop)
    }

    /// Whether `event` belongs to a window shortcut (consume it), and the action of a press.
    pub fn input(&mut self, event: &InputEvent) -> Option<Option<WindowAction>> {
        match event {
            InputEvent::Focus(false) => {
                self.held.clear();
                None
            }
            InputEvent::Key(key) => {
                if let Some(index) = self.held.iter().position(|held| *held == key.physical) {
                    if key.phase == KeyPhase::Release {
                        self.held.swap_remove(index);
                    }
                    return Some(None);
                }
                if key.phase != KeyPhase::Press {
                    return None;
                }
                let action = self.shortcuts.iter().find_map(|(shortcut, action)| {
                    shortcut
                        .matches(&key.logical, key.unmodified.as_ref(), key.modifiers)
                        .then_some(*action)
                })?;
                if key.physical != PhysicalKey::Unidentified && self.held.len() < 16 {
                    self.held.push(key.physical);
                }
                Some(Some(action))
            }
            _ => None,
        }
    }
}

/// The shipped fullscreen shortcut: Ctrl+Cmd+F on macOS, Ctrl+Shift+F11 elsewhere.
#[must_use]
pub fn default_fullscreen() -> Vec<String> {
    vec![if cfg!(target_os = "macos") {
        "ctrl+super+f".into()
    } else {
        "ctrl+shift+f11".into()
    }]
}

/// The shipped maximize shortcut: Ctrl+Shift+F10.
#[must_use]
pub fn default_maximize() -> Vec<String> {
    vec!["ctrl+shift+f10".into()]
}

/// The shipped shortcut for another window: Cmd+N on macOS, Ctrl+Shift+O elsewhere.
#[must_use]
pub fn default_new_window() -> Vec<String> {
    vec![if cfg!(target_os = "macos") {
        "super+n".into()
    } else {
        "ctrl+shift+o".into()
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use bterm_native_platform::input::{KeyCode, KeyEvent};

    fn key(logical: LogicalKey, phase: KeyPhase, modifiers: Modifiers) -> InputEvent {
        InputEvent::Key(KeyEvent {
            physical: PhysicalKey::Code(KeyCode::F11),
            location: bmux_frontend_runtime::input::KeyLocation::Standard,
            unmodified: None,
            logical,
            phase,
            modifiers,
            text: None,
        })
    }

    #[test]
    fn shortcuts_match_exact_modifiers_and_own_their_release() {
        let mut shortcuts = WindowShortcuts::new(&KeyboardConfiguration {
            toggle_fullscreen: vec!["ctrl+shift+f11".into()],
            ..KeyboardConfiguration::default()
        })
        .unwrap();
        let chord = Modifiers {
            control: true,
            shift: true,
            ..Modifiers::default()
        };
        let f11 = LogicalKey::Named(NamedKey::Function(11));
        assert_eq!(
            shortcuts.input(&key(f11.clone(), KeyPhase::Press, Modifiers::default())),
            None,
            "plain F11 reaches the pane"
        );
        assert_eq!(
            shortcuts.input(&key(f11.clone(), KeyPhase::Press, chord)),
            Some(Some(WindowAction::ToggleFullscreen))
        );
        assert_eq!(
            shortcuts.input(&key(f11.clone(), KeyPhase::Repeat, chord)),
            Some(None)
        );
        assert_eq!(
            shortcuts.input(&key(f11.clone(), KeyPhase::Release, Modifiers::default())),
            Some(None)
        );
        assert_eq!(
            shortcuts.input(&key(f11, KeyPhase::Release, Modifiers::default())),
            None
        );
    }

    #[test]
    fn shortcut_text_is_validated() {
        for bad in [
            "",
            "ctrl+",
            "hyper+f1",
            "ctrl+ctrl+a",
            "ctrl+f99",
            "ctrl+nope",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(WindowShortcuts::validate(&KeyboardConfiguration::default()).is_ok());
        let parsed = parse("super+ctrl+F").unwrap();
        assert!(parsed.modifiers.super_key && parsed.modifiers.control);
        assert_eq!(parsed.key, ShortcutKey::Character("f".into()));
    }
}
