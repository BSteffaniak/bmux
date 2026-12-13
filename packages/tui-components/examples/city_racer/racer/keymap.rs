//! The racer's keys: one table from keys to actions, which the screens read and the help
//! lists, so a key is bound in exactly one place.

use bmux_keyboard::{KeyCode, KeyStroke};

use crate::game::input::Control;

/// What a key asks for. Menus read the driving actions as directions: throttle and brake move
/// up and down, steering changes a value, and pause goes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    /// A held driving control.
    Drive(Control),
    /// Put the car back on the road.
    Reset,
    /// The next camera.
    Camera,
    /// Pause (and, in a menu, go back).
    Pause,
    /// Leave the game.
    Quit,
    /// The large map.
    Map,
    /// The next time of day (day, dusk, night, rain, the cycle).
    Time,
    /// Choose the menu entry.
    Select,
}

/// One key and what it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    /// The key (characters lowercase).
    pub key: KeyCode,
    /// Its action.
    pub action: Action,
}

/// Keys to actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    bindings: Vec<Binding>,
}

impl Default for Keymap {
    fn default() -> Self {
        let bind = |key, action| Binding { key, action };
        Self {
            bindings: vec![
                bind(KeyCode::Up, Action::Drive(Control::Throttle)),
                bind(KeyCode::Char('w'), Action::Drive(Control::Throttle)),
                bind(KeyCode::Down, Action::Drive(Control::Brake)),
                bind(KeyCode::Char('s'), Action::Drive(Control::Brake)),
                bind(KeyCode::Left, Action::Drive(Control::Left)),
                bind(KeyCode::Char('a'), Action::Drive(Control::Left)),
                bind(KeyCode::Right, Action::Drive(Control::Right)),
                bind(KeyCode::Char('d'), Action::Drive(Control::Right)),
                bind(KeyCode::Space, Action::Drive(Control::Handbrake)),
                bind(KeyCode::Char('r'), Action::Reset),
                bind(KeyCode::Char('c'), Action::Camera),
                bind(KeyCode::Char('m'), Action::Map),
                bind(KeyCode::Char('t'), Action::Time),
                bind(KeyCode::Char('p'), Action::Pause),
                bind(KeyCode::Escape, Action::Pause),
                bind(KeyCode::Enter, Action::Select),
                bind(KeyCode::Char('q'), Action::Quit),
            ],
        }
    }
}

impl Keymap {
    /// The action of `stroke`, if any: letters match in either case and with any modifiers
    /// (a held shift must not stop the car), and a space character is the space bar.
    #[must_use]
    pub fn action(&self, stroke: KeyStroke) -> Option<Action> {
        let key = normalize(stroke.key);
        if stroke.modifiers.ctrl || stroke.modifiers.alt {
            // Ctrl and Alt chords belong to the terminal and the host, except ctrl+c.
            return (key == KeyCode::Char('c') && stroke.modifiers.ctrl).then_some(Action::Quit);
        }
        self.bound(key)
    }

    /// The action a release of `stroke` ends: a release ends its key's hold whatever modifiers
    /// come with it (ctrl pressed while W is held must not leave the throttle stuck).
    #[must_use]
    pub fn released(&self, stroke: KeyStroke) -> Option<Action> {
        self.bound(normalize(stroke.key))
    }

    fn bound(&self, key: KeyCode) -> Option<Action> {
        self.bindings
            .iter()
            .find(|binding| binding.key == key)
            .map(|binding| binding.action)
    }

    /// The keys bound to `action`, as the help shows them (`↑/W`).
    #[must_use]
    pub fn keys(&self, action: Action) -> String {
        self.bindings
            .iter()
            .filter(|binding| binding.action == action)
            .map(|binding| key_name(binding.key))
            .collect::<Vec<_>>()
            .join("/")
    }

    /// The driving help, most important first (a narrow row keeps a prefix): `(keys, what they do)`.
    #[must_use]
    pub fn driving_help(&self) -> Vec<(String, &'static str)> {
        let steer = format!(
            "{} {}",
            self.keys(Action::Drive(Control::Left)),
            self.keys(Action::Drive(Control::Right))
        );
        vec![
            (self.keys(Action::Drive(Control::Throttle)), "throttle"),
            (self.keys(Action::Drive(Control::Brake)), "brake/reverse"),
            (steer, "steer"),
            // Pause and quit before the extras: a narrow help row drops entries from the end.
            (self.keys(Action::Pause), "pause"),
            (self.keys(Action::Quit), "quit"),
            (self.keys(Action::Drive(Control::Handbrake)), "handbrake"),
            (self.keys(Action::Reset), "reset"),
            (self.keys(Action::Camera), "camera"),
            (self.keys(Action::Map), "map"),
            (self.keys(Action::Time), "time of day"),
        ]
    }

    /// The menu help: `(keys, what they do)`.
    #[must_use]
    pub fn menu_help(&self) -> Vec<(String, &'static str)> {
        let change = format!(
            "{} {}",
            self.keys(Action::Drive(Control::Left)),
            self.keys(Action::Drive(Control::Right))
        );
        let up_down = format!(
            "{} {}",
            self.keys(Action::Drive(Control::Throttle)),
            self.keys(Action::Drive(Control::Brake))
        );
        vec![
            (up_down, "move"),
            (change, "change"),
            (self.keys(Action::Select), "choose"),
            (self.keys(Action::Pause), "back"),
            (self.keys(Action::Quit), "quit"),
        ]
    }
}

/// Lowercase letters, and a typed space as the space bar.
const fn normalize(key: KeyCode) -> KeyCode {
    match key {
        KeyCode::Char(' ') => KeyCode::Space,
        KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
        other => other,
    }
}

/// How the help names a key.
fn key_name(key: KeyCode) -> String {
    match key {
        KeyCode::Up => "↑".to_owned(),
        KeyCode::Down => "↓".to_owned(),
        KeyCode::Left => "←".to_owned(),
        KeyCode::Right => "→".to_owned(),
        KeyCode::Space => "space".to_owned(),
        KeyCode::Escape => "Esc".to_owned(),
        KeyCode::Enter => "Enter".to_owned(),
        KeyCode::Char(c) => c.to_ascii_uppercase().to_string(),
        other => format!("{other:?}"),
    }
}
