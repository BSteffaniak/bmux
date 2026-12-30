mod decoder;
mod parse;
mod terminal_adapter;

use bmux_config::{MAX_TIMEOUT_MS, MIN_TIMEOUT_MS};
use bmux_error::{Result, bail};
pub use bmux_keybind::RuntimeAction;
#[cfg(any(test, feature = "playbook-host"))]
use bmux_keybind::action_to_name;
use bmux_keybind::{action_to_config_name, parse_action};
use bmux_keyboard::encode::{KeyEncodingModes, encode_key_event};
use bmux_keyboard::{KeyCode, KeyEventKind as StrokeEventKind, KeyStroke};
use bmux_terminal::event::Event;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use switchy_time::Instant;

use decoder::ByteDecoder;
use parse::{parse_chord, parse_stroke};
use terminal_adapter::terminal_event_to_input_event;

// ============================================================================
// Types
// ============================================================================

#[derive(Debug, Clone)]
pub struct KeyBinding {
    pub chord: Vec<KeyStroke>,
    pub action: RuntimeAction,
}

#[derive(Debug, Clone)]
pub struct Keymap {
    timeout: Option<Duration>,
    global_bindings: Vec<KeyBinding>,
    runtime_bindings: Vec<KeyBinding>,
    scroll_bindings: Vec<KeyBinding>,
    modal_modes: BTreeMap<String, ModalMode>,
    initial_mode: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ModalModeConfig {
    pub label: String,
    pub passthrough: bool,
    pub bindings: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
struct ModalMode {
    label: String,
    passthrough: bool,
    /// The mode's own bindings, then what [`Keymap::with_prefix`] added.
    bindings: Vec<KeyBinding>,
    /// The prefix key, where pressing it twice sends it to the pane.
    prefix: Option<KeyStroke>,
}

#[derive(Debug, Clone)]
pub struct DoctorBinding {
    pub chord: String,
    pub action: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveKeyBinding {
    pub scope: String,
    pub chord: String,
    pub action: RuntimeAction,
    pub action_name: String,
}

#[derive(Debug, Clone)]
pub struct KeymapDoctorReport {
    pub global: Vec<DoctorBinding>,
    pub runtime: Vec<DoctorBinding>,
    /// What else the modes bind that a key can enter.
    pub modes: BTreeMap<String, Vec<DoctorBinding>>,
    pub scroll: Vec<DoctorBinding>,
    pub overlaps: Vec<String>,
    /// Bindings that a terminal without the kitty keyboard protocol cannot fire.
    pub kitty_only: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DecodedStroke {
    kind: bmux_terminal::event::KeyEventKind,
    stroke: KeyStroke,
    /// What the key types without modifiers, where the host reports it.
    unshifted: Option<char>,
    /// The key's stroke on a US keyboard, where it types a letter of another alphabet than Latin.
    us_stroke: Option<KeyStroke>,
    raw: Vec<u8>,
    /// What the key's release sends to a pane that asked for releases, where only the event
    /// knows it (a keypad key, a key with alternates).
    release: Option<Vec<u8>>,
}

impl DecodedStroke {
    /// The stroke a binding names the key by. Bindings name ASCII keys only.
    fn bound_as(&self) -> KeyStroke {
        self.us_stroke.unwrap_or(self.stroke)
    }

    const fn names(&self) -> KeyNames {
        KeyNames {
            typed: self.stroke.key,
            unshifted: self.unshifted,
        }
    }
}

/// What an event calls the key it is about, to find the press a release belongs to.
///
/// Shift can go down or up while a key is held, and then the release types another character
/// than the press did: `2` pressed is released as `@`. What the key types without Shift stays,
/// but a key that sends its text is only known by that text.
#[derive(Debug, Clone, Copy)]
struct KeyNames {
    typed: KeyCode,
    unshifted: Option<char>,
}

impl KeyNames {
    /// Whether both name one key: they share a name, whatever its case.
    fn same_key(self, other: Self) -> bool {
        let ours = self.each();
        other.each().iter().any(|name| ours.contains(name))
    }

    fn each(self) -> [KeyCode; 2] {
        let lowercase = |key| match key {
            KeyCode::Char(ch) => {
                let mut lower = ch.to_lowercase();
                match (lower.next(), lower.next()) {
                    (Some(lower), None) => KeyCode::Char(lower),
                    _ => key,
                }
            }
            key => key,
        };
        let typed = lowercase(self.typed);
        let unshifted = self
            .unshifted
            .map_or(typed, |ch| lowercase(KeyCode::Char(ch)));
        [typed, unshifted]
    }
}

#[derive(Debug, Clone)]
enum InputEvent {
    Key(DecodedStroke),
    #[allow(dead_code)]
    RawBytes(Vec<u8>),
}

pub struct InputProcessor {
    keymap: Keymap,
    decoder: ByteDecoder,
    pending: Option<PendingChord>,
    scroll_mode: bool,
    /// Keys were kept from the pane since [`Self::take_kept_from_pane`] last asked.
    kept_from_pane: bool,
    active_mode: Option<String>,
    enhanced: bool,
    key_encoding_modes: KeyEncodingModes,
    /// The kitty keyboard flags the focused pane's program pushed (0: legacy encoding).
    keyboard_flags: u8,
    /// Keys whose presses were forwarded to the pane while it asked for key releases (kitty
    /// keyboard flag 2), with how they were encoded: only their releases are forwarded, so a
    /// release of a key a binding consumed never reaches the pane.
    held: Vec<HeldKey>,
    /// The same for keys that make no stroke (modifiers alone, media keys): the release each
    /// is owed.
    held_alone: BTreeMap<bmux_terminal::event::KeyCode, Vec<u8>>,
    /// The last key pressed, while it is down and bmux took it: its repeats must be told from
    /// new presses ([`Self::needs_key_events`]).
    taken: Option<KeyNames>,
    /// The pane `held` keys were pressed in ([`Self::retarget`]).
    target: Option<switchy_uuid::Uuid>,
    /// Where chord timeouts read the time; tests substitute a manual clock.
    now: fn() -> Instant,
}

/// A key held down in the pane: its press, and the pane's modes as it was forwarded.
#[derive(Debug, Clone)]
struct HeldKey {
    names: KeyNames,
    stroke: KeyStroke,
    release: Option<Vec<u8>>,
    modes: KeyEncodingModes,
    keyboard_flags: u8,
}

#[derive(Debug)]
struct PendingChord {
    started_at: Instant,
    decoded: Vec<DecodedStroke>,
    /// Releases of keys whose presses are in `decoded`, waiting for the chord to resolve, each
    /// with how many of `decoded` came before it: they follow the presses to the pane in that
    /// order, or go nowhere when a binding takes them.
    released: Vec<(usize, DecodedStroke)>,
}

#[cfg(any(test, feature = "playbook-host"))]
fn tabs_focus_command(direction: &str) -> String {
    format!("plugin:bmux.tabs:focus-pane-in-direction --direction {direction}")
}

#[cfg(any(test, feature = "playbook-host"))]
fn tabs_resize_command(direction: &str) -> String {
    format!("plugin:bmux.tabs:resize-pane --direction {direction}")
}

#[cfg(any(test, feature = "playbook-host"))]
fn tabs_split_command(direction: &str) -> String {
    format!("plugin:bmux.tabs:split-pane --direction {direction}")
}

// ============================================================================
// Keymap
// ============================================================================

impl Keymap {
    #[cfg(any(test, feature = "playbook-host"))]
    pub(crate) fn default_runtime() -> Self {
        let runtime: BTreeMap<String, String> = [
            ("?", RuntimeAction::ShowHelp),
            ("[", RuntimeAction::EnterScrollMode),
            ("]", RuntimeAction::ExitScrollMode),
            ("ctrl+y", RuntimeAction::ScrollUpLine),
            ("ctrl+e", RuntimeAction::ScrollDownLine),
            ("page_up", RuntimeAction::ScrollUpPage),
            ("page_down", RuntimeAction::ScrollDownPage),
            ("g", RuntimeAction::ScrollTop),
            ("shift+g", RuntimeAction::ScrollBottom),
            ("v", RuntimeAction::BeginSelection),
            ("y", RuntimeAction::CopyScrollback),
            ("d", RuntimeAction::Detach),
            ("q", RuntimeAction::Quit),
        ]
        .into_iter()
        .map(|(key, action)| (key.to_string(), action_to_name(&action).to_string()))
        .chain([
            ("%".to_string(), tabs_split_command("vertical")),
            ("\"".to_string(), tabs_split_command("horizontal")),
            (
                "x".to_string(),
                "plugin:bmux.tabs:close-active-pane".to_string(),
            ),
            ("r".to_string(), "plugin:bmux.tabs:restart-pane".to_string()),
            ("o".to_string(), tabs_focus_command("next")),
            ("h".to_string(), tabs_focus_command("left")),
            ("l".to_string(), tabs_focus_command("right")),
            ("k".to_string(), tabs_focus_command("up")),
            ("j".to_string(), tabs_focus_command("down")),
            ("arrow_left".to_string(), tabs_focus_command("left")),
            ("arrow_right".to_string(), tabs_focus_command("right")),
            ("arrow_up".to_string(), tabs_focus_command("up")),
            ("arrow_down".to_string(), tabs_focus_command("down")),
            ("plus".to_string(), tabs_resize_command("increase")),
            ("minus".to_string(), tabs_resize_command("decrease")),
            ("shift+h".to_string(), tabs_resize_command("left")),
            ("shift+l".to_string(), tabs_resize_command("right")),
            ("shift+k".to_string(), tabs_resize_command("up")),
            ("shift+j".to_string(), tabs_resize_command("down")),
            ("shift+arrow_left".to_string(), tabs_resize_command("left")),
            (
                "shift+arrow_right".to_string(),
                tabs_resize_command("right"),
            ),
            ("shift+arrow_up".to_string(), tabs_resize_command("up")),
            ("shift+arrow_down".to_string(), tabs_resize_command("down")),
        ])
        .chain(std::iter::once((
            "shift+c".to_string(),
            "plugin:bmux.workspaces:new-session".to_string(),
        )))
        .collect();

        let global = BTreeMap::new();
        let scroll = default_scroll_bindings();
        Self::from_parts_with_scroll("ctrl+a", None, &runtime, &global, &scroll)
            .expect("default keymap must be valid")
    }

    #[cfg(test)]
    pub(crate) fn from_parts(
        prefix: &str,
        timeout_ms: Option<u64>,
        runtime: &BTreeMap<String, String>,
        global: &BTreeMap<String, String>,
    ) -> Result<Self> {
        Self::from_parts_with_scroll(
            prefix,
            timeout_ms,
            runtime,
            global,
            &default_scroll_bindings(),
        )
    }

    #[cfg(any(test, feature = "playbook-host"))]
    pub(crate) fn from_parts_with_scroll(
        prefix: &str,
        timeout_ms: Option<u64>,
        runtime: &BTreeMap<String, String>,
        global: &BTreeMap<String, String>,
        scroll: &BTreeMap<String, String>,
    ) -> Result<Self> {
        if let Some(timeout_ms) = timeout_ms
            && !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&timeout_ms)
        {
            bail!("keymap timeout_ms must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}");
        }

        let prefix_stroke = parse_stroke(prefix)?;
        let mut runtime_bindings = Vec::new();
        let mut global_bindings = Vec::new();
        let mut scroll_bindings = Vec::new();

        for (binding, action_name) in runtime {
            let mut chord = vec![prefix_stroke];
            chord.extend(parse_chord(binding)?);
            runtime_bindings.push(KeyBinding {
                chord,
                action: parse_action(action_name)?,
            });
        }

        for (binding, action_name) in global {
            global_bindings.push(KeyBinding {
                chord: parse_chord(binding)?,
                action: parse_action(action_name)?,
            });
        }

        for (binding, action_name) in scroll {
            scroll_bindings.push(KeyBinding {
                chord: parse_chord(binding)?,
                action: parse_action(action_name)?,
            });
        }

        validate_no_duplicate_chords(&runtime_bindings, "runtime")?;
        validate_no_duplicate_chords(&global_bindings, "global")?;
        validate_no_duplicate_chords(&scroll_bindings, "scroll")?;

        Ok(Self {
            timeout: timeout_ms.map(Duration::from_millis),
            global_bindings,
            runtime_bindings,
            scroll_bindings,
            modal_modes: BTreeMap::new(),
            initial_mode: None,
        })
    }

    pub(crate) fn from_modal_parts_with_scroll(
        timeout_ms: Option<u64>,
        initial_mode: &str,
        modes: &BTreeMap<String, ModalModeConfig>,
        global: &BTreeMap<String, String>,
        scroll: &BTreeMap<String, String>,
    ) -> Result<Self> {
        if let Some(timeout_ms) = timeout_ms
            && !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&timeout_ms)
        {
            bail!("keymap timeout_ms must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}");
        }

        let mut modal_modes = BTreeMap::new();
        for (mode_id, mode_config) in modes {
            let canonical_mode_id = canonical_mode_id(mode_id);
            if canonical_mode_id.is_empty() {
                bail!("keybindings.modes contains an empty mode id");
            }
            if modal_modes.contains_key(&canonical_mode_id) {
                bail!("duplicate modal mode id '{canonical_mode_id}'");
            }

            let mut mode_bindings = Vec::new();
            for (binding, action_name) in &mode_config.bindings {
                mode_bindings.push(KeyBinding {
                    chord: parse_chord(binding)?,
                    action: parse_action(action_name)?,
                });
            }
            validate_no_duplicate_chords(&mode_bindings, &format!("mode.{mode_id}"))?;

            modal_modes.insert(
                canonical_mode_id,
                ModalMode {
                    label: mode_config.label.clone(),
                    passthrough: mode_config.passthrough,
                    bindings: mode_bindings,
                    prefix: None,
                },
            );
        }

        let initial_mode = canonical_mode_id(initial_mode);
        if initial_mode.is_empty() {
            bail!("keybindings.initial_mode must not be empty");
        }
        if !modal_modes.contains_key(&initial_mode) {
            bail!("keybindings.initial_mode '{initial_mode}' is not defined");
        }

        for (mode_id, mode) in &modal_modes {
            for binding in &mode.bindings {
                if let RuntimeAction::EnterMode(target_mode) = &binding.action
                    && !modal_modes.contains_key(target_mode)
                {
                    bail!(
                        "mode '{mode_id}' references undefined enter_mode target '{target_mode}'"
                    );
                }
            }
        }

        let mut global_bindings = Vec::new();
        for (binding, action_name) in global {
            global_bindings.push(KeyBinding {
                chord: parse_chord(binding)?,
                action: parse_action(action_name)?,
            });
        }
        validate_no_duplicate_chords(&global_bindings, "global")?;

        let mut scroll_bindings = Vec::new();
        for (binding, action_name) in scroll {
            scroll_bindings.push(KeyBinding {
                chord: parse_chord(binding)?,
                action: parse_action(action_name)?,
            });
        }
        validate_no_duplicate_chords(&scroll_bindings, "scroll")?;

        Ok(Self {
            timeout: timeout_ms.map(Duration::from_millis),
            global_bindings,
            runtime_bindings: Vec::new(),
            scroll_bindings,
            modal_modes,
            initial_mode: Some(initial_mode),
        })
    }

    /// Adds the `runtime` table: after `prefix` in passthrough modes (nowhere when it is
    /// empty), and without it in mode `normal`. A chord gives way to the global bindings and
    /// the mode's own ones: to the same chord, to one it starts with, and to one that starts
    /// with it.
    pub(crate) fn with_prefix(
        mut self,
        prefix: &str,
        runtime: &BTreeMap<String, String>,
    ) -> Result<Self> {
        let prefix = match prefix.trim() {
            "" => None,
            prefix => Some(
                parse_stroke(prefix)
                    .map_err(|error| bmux_error::err!("keybindings.prefix: {error}"))?,
            ),
        };
        let mut table = Vec::new();
        for (binding, action_name) in runtime {
            let action = parse_action(action_name)?;
            if let RuntimeAction::EnterMode(target_mode) = &action
                && !self.modal_modes.contains_key(target_mode)
            {
                bail!("keybindings.runtime references undefined enter_mode target '{target_mode}'");
            }
            table.push(KeyBinding {
                chord: parse_chord(binding)?,
                action,
            });
        }
        validate_no_duplicate_chords(&table, "runtime")?;

        for (mode_id, mode) in &mut self.modal_modes {
            let before = match prefix {
                Some(prefix) if mode.passthrough => vec![prefix],
                None if mode.passthrough => continue,
                _ if mode_id == "normal" => Vec::new(),
                _ => continue,
            };
            let taken: Vec<_> = self.global_bindings.iter().chain(&mode.bindings).collect();
            if taken.iter().all(|own| own.chord != before) {
                mode.prefix = before.first().copied();
            }
            let added: Vec<_> = table
                .iter()
                .map(|binding| KeyBinding {
                    chord: [before.as_slice(), &binding.chord].concat(),
                    action: binding.action.clone(),
                })
                .filter(|binding| {
                    taken.iter().all(|own| {
                        !own.chord.starts_with(&binding.chord)
                            && !binding.chord.starts_with(&own.chord)
                    })
                })
                .collect();
            mode.bindings.extend(added);
        }

        // For the doctor: the chords after the prefix, wherever they work.
        for mode_id in self.reachable_modes() {
            let mode = &self.modal_modes[&mode_id];
            let Some(prefix) = mode.prefix else { continue };
            for binding in &table {
                let chord = [&[prefix], binding.chord.as_slice()].concat();
                if mode
                    .bindings
                    .iter()
                    .any(|own| own.chord == chord && own.action == binding.action)
                    && self.runtime_bindings.iter().all(|own| own.chord != chord)
                {
                    self.runtime_bindings.push(KeyBinding {
                        chord,
                        action: binding.action.clone(),
                    });
                }
            }
        }
        Ok(self)
    }

    /// The initial mode and those that some binding enters.
    pub(crate) fn reachable_modes(&self) -> BTreeSet<String> {
        let mut reachable = BTreeSet::new();
        let mut next: Vec<&str> = self.initial_mode.as_deref().into_iter().collect();
        while let Some(mode_id) = next.pop() {
            let Some(mode) = self.modal_modes.get(mode_id) else {
                continue;
            };
            if !reachable.insert(mode_id.to_owned()) {
                continue;
            }
            for binding in self
                .global_bindings
                .iter()
                .chain(&self.scroll_bindings)
                .chain(&mode.bindings)
            {
                if let RuntimeAction::EnterMode(target) = &binding.action {
                    next.push(target);
                }
            }
        }
        reachable
    }

    /// The prefix key in `mode_id`, unless it is off or bound to something itself.
    pub(crate) fn mode_prefix(&self, mode_id: &str) -> Option<KeyStroke> {
        self.modal_mode(mode_id)?.prefix
    }

    /// Whether pressing the prefix key of `mode_id` twice sends it to the pane, and runs nothing.
    pub(crate) fn doubled_prefix_is_sent(&self, mode_id: &str) -> bool {
        self.mode_prefix(mode_id)
            .is_some_and(|prefix| !self.has_any_prefix_for_mode(mode_id, &[prefix, prefix]))
    }

    /// Whether `strokes` are the prefix key of `mode_id` pressed twice.
    pub(crate) fn is_doubled_prefix(&self, mode_id: &str, strokes: &[KeyStroke]) -> bool {
        self.mode_prefix(mode_id)
            .is_some_and(|prefix| binding_notation(strokes) == [prefix, prefix])
    }

    /// The bindings that work in `mode_id`, each with its scope: `global` or the mode's id.
    pub(crate) fn bindings_in_mode(&self, mode_id: &str) -> Vec<(String, &KeyBinding)> {
        let own = self
            .modal_mode(mode_id)
            .into_iter()
            .flat_map(|mode| &mode.bindings)
            .filter(|binding| {
                self.global_bindings
                    .iter()
                    .all(|global| global.chord != binding.chord)
            })
            .map(|binding| (canonical_mode_id(mode_id), binding));
        self.global_bindings
            .iter()
            .map(|binding| ("global".to_owned(), binding))
            .chain(own)
            .collect()
    }

    fn exact_action(&self, strokes: &[KeyStroke]) -> Option<RuntimeAction> {
        if let Some(initial_mode) = &self.initial_mode {
            return self.exact_action_for_mode(initial_mode, strokes);
        }
        find_exact(&self.global_bindings, strokes)
            .or_else(|| find_exact(&self.runtime_bindings, strokes))
    }

    fn exact_action_for_mode(&self, mode_id: &str, strokes: &[KeyStroke]) -> Option<RuntimeAction> {
        self.modal_mode(mode_id).map_or_else(
            || self.exact_action(strokes),
            |mode| {
                find_exact(&self.global_bindings, strokes)
                    .or_else(|| find_exact(&mode.bindings, strokes))
            },
        )
    }

    fn has_longer_match(&self, strokes: &[KeyStroke]) -> bool {
        if let Some(initial_mode) = &self.initial_mode {
            return self.has_longer_match_for_mode(initial_mode, strokes);
        }
        has_longer_prefix(&self.global_bindings, strokes)
            || has_longer_prefix(&self.runtime_bindings, strokes)
    }

    fn has_longer_match_for_mode(&self, mode_id: &str, strokes: &[KeyStroke]) -> bool {
        self.modal_mode(mode_id).map_or_else(
            || self.has_longer_match(strokes),
            |mode| {
                has_longer_prefix(&self.global_bindings, strokes)
                    || has_longer_prefix(&mode.bindings, strokes)
            },
        )
    }

    fn has_any_prefix(&self, strokes: &[KeyStroke]) -> bool {
        if let Some(initial_mode) = &self.initial_mode {
            return self.has_any_prefix_for_mode(initial_mode, strokes);
        }
        has_any_prefix(&self.global_bindings, strokes)
            || has_any_prefix(&self.runtime_bindings, strokes)
    }

    fn has_any_prefix_for_mode(&self, mode_id: &str, strokes: &[KeyStroke]) -> bool {
        self.modal_mode(mode_id).map_or_else(
            || self.has_any_prefix(strokes),
            |mode| {
                has_any_prefix(&self.global_bindings, strokes)
                    || has_any_prefix(&mode.bindings, strokes)
            },
        )
    }

    fn mode_passthrough(&self, mode_id: &str) -> bool {
        self.modal_mode(mode_id)
            .is_some_and(|mode| mode.passthrough)
    }

    fn modal_mode(&self, mode_id: &str) -> Option<&ModalMode> {
        self.modal_modes.get(&canonical_mode_id(mode_id))
    }

    #[must_use]
    pub fn mode_label(&self, mode_id: &str) -> Option<&str> {
        self.modal_mode(mode_id).map(|mode| mode.label.as_str())
    }

    #[must_use]
    pub fn initial_mode_id(&self) -> Option<&str> {
        self.initial_mode.as_deref()
    }

    fn exact_scroll_action(&self, strokes: &[KeyStroke]) -> Option<RuntimeAction> {
        find_exact(&self.scroll_bindings, strokes)
    }

    fn has_longer_scroll_match(&self, strokes: &[KeyStroke]) -> bool {
        has_longer_prefix(&self.scroll_bindings, strokes)
    }

    fn has_any_scroll_prefix(&self, strokes: &[KeyStroke]) -> bool {
        has_any_prefix(&self.scroll_bindings, strokes)
    }

    #[must_use]
    pub fn doctor_lines(&self) -> Vec<String> {
        let report = self.doctor_report();
        let mut lines = Vec::new();

        lines.push("Global bindings:".to_string());
        if report.global.is_empty() {
            lines.push("  (none)".to_string());
        } else {
            for binding in &report.global {
                lines.push(format!("  {} -> {}", binding.chord, binding.action));
            }
        }

        lines.push("Runtime bindings (prefix applied):".to_string());
        if report.runtime.is_empty() {
            lines.push("  (none)".to_string());
        } else {
            for binding in &report.runtime {
                lines.push(format!("  {} -> {}", binding.chord, binding.action));
            }
        }

        for (mode_id, bindings) in &report.modes {
            lines.push(format!("Mode {mode_id} bindings:"));
            for binding in bindings {
                lines.push(format!("  {} -> {}", binding.chord, binding.action));
            }
        }

        lines.push("Scroll bindings:".to_string());
        if report.scroll.is_empty() {
            lines.push("  (none)".to_string());
        } else {
            for binding in &report.scroll {
                lines.push(format!("  {} -> {}", binding.chord, binding.action));
            }
        }

        if report.overlaps.is_empty() {
            lines.push("Overlaps: none".to_string());
        } else {
            lines.push("Overlaps (longest match wins):".to_string());
            for overlap in &report.overlaps {
                lines.push(format!("  - {overlap}"));
            }
        }

        if !report.kitty_only.is_empty() {
            lines.push("Only with the kitty keyboard protocol:".to_string());
            for note in &report.kitty_only {
                lines.push(format!("  - {note}"));
            }
        }

        lines
    }

    #[must_use]
    pub fn doctor_report(&self) -> KeymapDoctorReport {
        let global = self
            .global_bindings
            .iter()
            .map(|binding| DoctorBinding {
                chord: chord_to_string(&binding.chord),
                action: action_to_config_name(&binding.action),
            })
            .collect();

        let runtime = self
            .runtime_bindings
            .iter()
            .map(|binding| DoctorBinding {
                chord: chord_to_string(&binding.chord),
                action: action_to_config_name(&binding.action),
            })
            .collect();

        let scroll = self
            .scroll_bindings
            .iter()
            .map(|binding| DoctorBinding {
                chord: chord_to_string(&binding.chord),
                action: action_to_config_name(&binding.action),
            })
            .collect();

        let modes = self
            .reachable_modes()
            .into_iter()
            .map(|mode_id| {
                let bindings = self
                    .bindings_in_mode(&mode_id)
                    .into_iter()
                    .filter(|(scope, binding)| {
                        *scope == mode_id
                            && !self.runtime_bindings.iter().any(|runtime| {
                                runtime.chord == binding.chord && runtime.action == binding.action
                            })
                    })
                    .map(|(_, binding)| DoctorBinding {
                        chord: chord_to_string(&binding.chord),
                        action: action_to_config_name(&binding.action),
                    })
                    .collect::<Vec<_>>();
                (mode_id, bindings)
            })
            .filter(|(_, bindings)| !bindings.is_empty())
            .collect();

        KeymapDoctorReport {
            global,
            runtime,
            modes,
            scroll,
            overlaps: self.overlap_warnings(),
            kitty_only: self.kitty_only_bindings(),
        }
    }

    /// Bindings with a key that a terminal without the kitty keyboard protocol sends as another
    /// one: Ctrl+4 is the byte of Ctrl+`\`, and arrives as that.
    fn kitty_only_bindings(&self) -> Vec<String> {
        let mut notes = Vec::new();
        let modes = self
            .modal_modes
            .iter()
            .map(|(id, mode)| (format!("mode {id}"), &mode.bindings));
        // The bindings behind the prefix are in the runtime scope and in each passthrough mode.
        let runtime = |binding: &KeyBinding| {
            self.runtime_bindings
                .iter()
                .any(|runtime| runtime.chord == binding.chord && runtime.action == binding.action)
        };
        for (scope, bindings) in [
            ("global".to_owned(), &self.global_bindings),
            ("runtime".to_owned(), &self.runtime_bindings),
            ("scroll".to_owned(), &self.scroll_bindings),
        ]
        .into_iter()
        .chain(modes)
        {
            for binding in bindings {
                if scope.starts_with("mode ") && runtime(binding) {
                    continue;
                }
                for stroke in &binding.chord {
                    if let Some(arrives) = legacy_alias(*stroke) {
                        notes.push(format!(
                            "{scope} '{}': other terminals send '{}' for '{}'",
                            chord_to_string(&binding.chord),
                            chord_to_string(&[arrives]),
                            chord_to_string(&[*stroke]),
                        ));
                    }
                }
            }
        }
        notes
    }

    #[must_use]
    pub fn primary_binding_for_action(&self, action: &RuntimeAction) -> Option<String> {
        if let Some(mode_id) = self.initial_mode.as_deref() {
            return self.primary_binding_for_action_in_mode(mode_id, action);
        }
        primary_binding_for_sets(
            action,
            [
                (0_u8, &self.global_bindings),
                (1_u8, &self.runtime_bindings),
            ],
        )
    }

    #[must_use]
    pub fn primary_scroll_binding_for_action(&self, action: &RuntimeAction) -> Option<String> {
        primary_binding_for_sets(action, [(0_u8, &self.scroll_bindings)])
    }

    #[must_use]
    pub fn primary_binding_for_action_in_mode(
        &self,
        mode_id: &str,
        action: &RuntimeAction,
    ) -> Option<String> {
        if let Some(mode) = self.modal_mode(mode_id) {
            return primary_binding_for_sets(
                action,
                [(0_u8, &self.global_bindings), (1_u8, &mode.bindings)],
            );
        }
        primary_binding_for_sets(
            action,
            [
                (0_u8, &self.global_bindings),
                (1_u8, &self.runtime_bindings),
            ],
        )
    }

    #[must_use]
    pub fn active_bindings_for_state(
        &self,
        mode_id: Option<&str>,
        scroll_mode: bool,
    ) -> Vec<ActiveKeyBinding> {
        let mut entries = Vec::new();
        let mut occupied_chords = BTreeSet::new();

        if scroll_mode {
            push_active_bindings(
                &mut entries,
                &mut occupied_chords,
                "scroll",
                &self.scroll_bindings,
            );
        }

        if let Some(mode_id) = mode_id
            && let Some(mode) = self.modal_mode(mode_id)
        {
            push_active_bindings(
                &mut entries,
                &mut occupied_chords,
                "global",
                &self.global_bindings,
            );
            push_active_bindings(
                &mut entries,
                &mut occupied_chords,
                &canonical_mode_id(mode_id),
                &mode.bindings,
            );
            return entries;
        }

        push_active_bindings(
            &mut entries,
            &mut occupied_chords,
            "global",
            &self.global_bindings,
        );
        push_active_bindings(
            &mut entries,
            &mut occupied_chords,
            "runtime",
            &self.runtime_bindings,
        );
        entries
    }

    #[must_use]
    pub fn overlap_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();

        warnings.extend(find_overlaps(&self.runtime_bindings, "runtime"));
        warnings.extend(find_overlaps(&self.global_bindings, "global"));
        warnings.extend(find_overlaps(&self.scroll_bindings, "scroll"));

        for global in &self.global_bindings {
            for runtime in &self.runtime_bindings {
                if global.chord == runtime.chord {
                    warnings.push(format!(
                        "global '{}' overrides runtime '{}'",
                        chord_to_string(&global.chord),
                        chord_to_string(&runtime.chord)
                    ));
                }
            }
        }

        warnings
    }
}

#[cfg(any(test, feature = "playbook-host"))]
fn default_scroll_bindings() -> BTreeMap<String, String> {
    [
        ("escape", RuntimeAction::ExitScrollMode),
        ("ctrl+a ]", RuntimeAction::ExitScrollMode),
        ("enter", RuntimeAction::ConfirmScrollback),
        ("arrow_left", RuntimeAction::MoveCursorLeft),
        ("arrow_right", RuntimeAction::MoveCursorRight),
        ("arrow_up", RuntimeAction::MoveCursorUp),
        ("arrow_down", RuntimeAction::MoveCursorDown),
        ("h", RuntimeAction::MoveCursorLeft),
        ("l", RuntimeAction::MoveCursorRight),
        ("k", RuntimeAction::MoveCursorUp),
        ("j", RuntimeAction::MoveCursorDown),
        ("ctrl+y", RuntimeAction::ScrollUpLine),
        ("ctrl+e", RuntimeAction::ScrollDownLine),
        ("ctrl+f", RuntimeAction::ScrollDownPage),
        ("ctrl+u", RuntimeAction::ScrollUpHalfPage),
        ("ctrl+d", RuntimeAction::ScrollDownHalfPage),
        ("0", RuntimeAction::MoveCursorLineStart),
        ("home", RuntimeAction::MoveCursorLineStart),
        ("$", RuntimeAction::MoveCursorLineEnd),
        ("end", RuntimeAction::MoveCursorLineEnd),
        ("w", RuntimeAction::MoveCursorNextWord),
        ("b", RuntimeAction::MoveCursorPreviousWord),
        ("e", RuntimeAction::MoveCursorWordEnd),
        ("page_up", RuntimeAction::ScrollUpPage),
        ("page_down", RuntimeAction::ScrollDownPage),
        ("g", RuntimeAction::ScrollTop),
        ("shift+g", RuntimeAction::ScrollBottom),
        ("v", RuntimeAction::BeginSelection),
        ("shift+v", RuntimeAction::BeginLineSelection),
        ("ctrl+v", RuntimeAction::BeginBlockSelection),
        ("y", RuntimeAction::CopyScrollback),
        ("/", RuntimeAction::SearchForward),
        ("?", RuntimeAction::SearchBackward),
        ("n", RuntimeAction::SearchNext),
        ("shift+n", RuntimeAction::SearchPrevious),
    ]
    .into_iter()
    .map(|(key, action)| (key.to_string(), action_to_name(&action).to_string()))
    .collect()
}

// ============================================================================
// InputProcessor
// ============================================================================

impl InputProcessor {
    pub(crate) fn new(keymap: Keymap, enhanced: bool) -> Self {
        let active_mode = keymap.initial_mode.clone();
        Self {
            keymap,
            decoder: ByteDecoder::default(),
            pending: None,
            scroll_mode: false,
            kept_from_pane: false,
            active_mode,
            enhanced,
            key_encoding_modes: KeyEncodingModes::default(),
            keyboard_flags: 0,
            held: Vec::new(),
            held_alone: BTreeMap::new(),
            taken: None,
            target: None,
            now: Instant::now,
        }
    }

    /// Reads chord timeouts from `now` instead of the system clock.
    #[cfg(test)]
    pub(crate) fn with_clock(mut self, now: fn() -> Instant) -> Self {
        self.now = now;
        self
    }

    #[allow(dead_code)]
    pub(crate) fn process_chunk(&mut self, bytes: &[u8]) -> Vec<RuntimeAction> {
        self.process_stream_bytes(bytes)
    }

    pub(crate) fn process_stream_bytes(&mut self, bytes: &[u8]) -> Vec<RuntimeAction> {
        let mut actions = Vec::new();

        if self.pending_timed_out() {
            self.resolve_pending(&mut actions, true);
        }

        let events = self.decoder.feed_events(bytes);
        actions.extend(self.process_input_events(events));
        actions
    }

    #[allow(clippy::needless_pass_by_value)]
    pub(crate) fn process_terminal_event(&mut self, event: Event) -> Vec<RuntimeAction> {
        let mut actions = Vec::new();
        if self.pending_timed_out() {
            self.resolve_pending(&mut actions, true);
        }

        // Before the pane's encoding: a release says nothing to a pane that did not ask.
        if let Event::Key(key) = &event
            && key.kind == bmux_terminal::event::KeyEventKind::Release
            && let Some(names) = terminal_adapter::key_names(key)
        {
            self.taken = self.taken.filter(|taken| !taken.same_key(names));
        }

        let Some(input_event) = terminal_event_to_input_event(
            &event,
            self.enhanced,
            self.key_encoding_modes,
            self.keyboard_flags,
        ) else {
            return actions;
        };
        if let InputEvent::RawBytes(raw) = &input_event
            && let Event::Key(key) = &event
        {
            self.process_strokeless_key(key, raw, &mut actions);
            return actions;
        }
        let InputEvent::Key(decoded) = &input_event else {
            return actions;
        };
        let names = decoded.names();
        if decoded.kind == bmux_terminal::event::KeyEventKind::Release {
            self.process_release(decoded.clone(), &mut actions);
            return actions;
        }
        // A prefix key that goes to the pane (the second press, or one that timed out) counts:
        // its next repeat must not begin a chord.
        let is_prefix = self.is_prefix(decoded.bound_as());
        let done = self.process_input_events(std::iter::once(input_event));
        let typed = !done.is_empty()
            && done.iter().all(|action| {
                matches!(
                    action,
                    RuntimeAction::ForwardToPane(_) | RuntimeAction::ForwardUntyped(_)
                )
            });
        self.taken = (is_prefix || !typed).then_some(names);
        actions.extend(done);
        actions
    }

    /// Whether the terminal must report repeats and releases for the keys pressed so far: while
    /// a chord is unfinished, a key that bmux took is down (a binding runs once however long it
    /// is held), keys do not go to the pane, or a pane still waits for releases of keys it holds.
    /// A key that only types into a pane needs neither.
    ///
    /// The answer follows a press, and is in time for its first repeat: that comes a few hundred
    /// milliseconds later. A release that never gets here (the terminal lost the focus, or a
    /// surface that the key opened took it) keeps the answer until the next key.
    pub(crate) fn needs_key_events(&self) -> bool {
        self.pending.is_some()
            || self.taken.is_some()
            || !self.held.is_empty()
            || !self.held_alone.is_empty()
            || self.scroll_mode
            || self
                .active_mode
                .as_deref()
                .is_some_and(|mode_id| !self.keymap.mode_passthrough(mode_id))
    }

    /// Whether `stroke` is the prefix key.
    fn is_prefix(&self, stroke: KeyStroke) -> bool {
        self.active_mode
            .as_deref()
            .is_some_and(|mode_id| self.keymap.is_doubled_prefix(mode_id, &[stroke, stroke]))
    }

    /// A key that makes no stroke (a modifier alone, a media key), as `raw` for the pane. As for
    /// others, a pane gets the release of a press it got, wherever input goes by then.
    fn process_strokeless_key(
        &mut self,
        key: &bmux_terminal::event::KeyEvent,
        raw: &[u8],
        actions: &mut Vec<RuntimeAction>,
    ) {
        let released = key.kind == bmux_terminal::event::KeyEventKind::Release;
        if self.scroll_mode && !released {
            // Kept from the pane as other keys are, but not worth a hint: a modifier only comes
            // before the key it modifies.
            return;
        }
        if self.keyboard_flags & bmux_keyboard::encode::flags::REPORT_EVENT_TYPES != 0 {
            if released {
                if self.held_alone.remove(&key.code).is_none() {
                    return;
                }
            } else if let Some(release) = terminal_adapter::release_bytes(
                key,
                self.enhanced,
                self.key_encoding_modes,
                self.keyboard_flags,
            ) {
                self.held_alone.insert(key.code, release);
            }
        }
        if !raw.is_empty() {
            actions.push(RuntimeAction::ForwardUntyped(raw.to_vec()));
        }
    }

    /// A key release (only ever encoded for a pane that asked for releases): forwarded when the
    /// key's press was, held back while its press waits in a chord, dropped otherwise (a binding
    /// took the press, or it was pressed before bmux saw it).
    fn process_release(&mut self, decoded: DecodedStroke, actions: &mut Vec<RuntimeAction>) {
        let key = decoded.names();
        if let Some(pending) = &mut self.pending
            && pending
                .decoded
                .iter()
                .any(|pressed| pressed.names().same_key(key))
        {
            pending.released.push((pending.decoded.len(), decoded));
            return;
        }
        self.forward_release(decoded, actions);
    }

    /// Forget that the key `names` names is held in the pane; whether it was. A key that
    /// repeated after Shift changed is held under both characters, and let go of under both.
    fn let_go(&mut self, names: KeyNames) -> bool {
        let held = self.held.len();
        self.held.retain(|key| !key.names.same_key(names));
        self.held.len() < held
    }

    /// Forward a release if the pane got the key's press.
    fn forward_release(&mut self, release: DecodedStroke, actions: &mut Vec<RuntimeAction>) {
        if self.let_go(release.names()) && !release.raw.is_empty() {
            actions.push(RuntimeAction::ForwardUntyped(release.raw));
        }
    }

    /// Whether scroll mode kept keys from the pane since this was last asked.
    pub(crate) const fn take_kept_from_pane(&mut self) -> bool {
        std::mem::replace(&mut self.kept_from_pane, false)
    }

    /// Forward a resolved chord's keys to the pane, with the releases that arrived while it was
    /// pending, and remember which keys stay held there. In scroll mode the pane gets only the
    /// releases of keys it already holds.
    fn forward_pending(&mut self, pending: PendingChord, actions: &mut Vec<RuntimeAction>) {
        if self.scroll_mode {
            self.kept_from_pane = true;
            for (_, release) in pending.released {
                self.forward_release(release, actions);
            }
            return;
        }
        let reports_releases =
            self.keyboard_flags & bmux_keyboard::encode::flags::REPORT_EVENT_TYPES != 0;
        let mut bytes = Vec::new();
        let mut released = pending.released.into_iter().peekable();
        for (index, decoded) in pending.decoded.into_iter().enumerate() {
            bytes.extend_from_slice(&decoded.raw);
            if reports_releases {
                let names = decoded.names();
                self.let_go(names);
                self.held.push(HeldKey {
                    names,
                    stroke: decoded.stroke,
                    release: decoded.release,
                    modes: self.key_encoding_modes,
                    keyboard_flags: self.keyboard_flags,
                });
            }
            while let Some((_, release)) = released.next_if(|(after, _)| *after <= index + 1) {
                if self.let_go(release.names()) {
                    bytes.extend_from_slice(&release.raw);
                }
            }
        }
        if !bytes.is_empty() {
            actions.push(RuntimeAction::ForwardToPane(bytes));
        }
    }

    /// Input goes to `target` (the focused pane) from now on. When that is another pane than
    /// the one keys are held down in, those keys are released there: returns that pane and the
    /// releases to write to it, encoded as it asked for them. The new pane never sees a release
    /// for a press it did not get.
    pub(crate) fn retarget(
        &mut self,
        target: Option<switchy_uuid::Uuid>,
    ) -> Option<(switchy_uuid::Uuid, Vec<u8>)> {
        if target == self.target {
            return None;
        }
        let previous = std::mem::replace(&mut self.target, target);
        let held = std::mem::take(&mut self.held);
        let held_alone = std::mem::take(&mut self.held_alone);
        let previous = previous?;
        let mut bytes = Vec::new();
        for key in held {
            if let Some(release) = key.release.or_else(|| {
                encode_key_event(
                    &key.stroke,
                    bmux_keyboard::encode::KeyAlternates::default(),
                    StrokeEventKind::Release,
                    self.enhanced,
                    key.modes,
                    key.keyboard_flags,
                )
            }) {
                bytes.extend_from_slice(&release);
            }
        }
        for release in held_alone.into_values() {
            bytes.extend_from_slice(&release);
        }
        (!bytes.is_empty()).then_some((previous, bytes))
    }

    fn process_input_events<I>(&mut self, events: I) -> Vec<RuntimeAction>
    where
        I: IntoIterator<Item = InputEvent>,
    {
        let mut actions = Vec::new();

        for event in events {
            match event {
                InputEvent::Key(decoded) => {
                    if self.is_prefix_repeat(&decoded) {
                        self.repeat_prefix(decoded, &mut actions);
                        continue;
                    }
                    if self.pending.is_none() {
                        self.pending = Some(PendingChord {
                            started_at: (self.now)(),
                            decoded: vec![decoded],
                            released: Vec::new(),
                        });
                    } else if let Some(pending) = &mut self.pending {
                        pending.decoded.push(decoded);
                    }
                    self.resolve_pending(&mut actions, false);
                }
                InputEvent::RawBytes(raw) => {
                    if !raw.is_empty() {
                        actions.push(RuntimeAction::ForwardToPane(raw));
                    }
                }
            }
        }

        actions
    }

    /// Whether `decoded` only says that the prefix key is still held: no press of it, so it
    /// neither starts a chord nor goes on with one.
    fn is_prefix_repeat(&self, decoded: &DecodedStroke) -> bool {
        let stroke = decoded.bound_as();
        decoded.kind == bmux_terminal::event::KeyEventKind::Repeat
            && self.is_prefix(stroke)
            && self.pending.as_ref().map_or_else(
                || !self.scroll_mode || self.keymap.exact_scroll_action(&[stroke]).is_none(),
                |pending| {
                    pending
                        .decoded
                        .iter()
                        .all(|key| self.is_prefix(key.bound_as()))
                },
            )
    }

    /// The pane gets the repeats of a prefix key whose press it got: the second one, or one that
    /// timed out.
    fn repeat_prefix(&mut self, decoded: DecodedStroke, actions: &mut Vec<RuntimeAction>) {
        let sent = self
            .active_mode
            .as_deref()
            .is_some_and(|mode_id| self.keymap.doubled_prefix_is_sent(mode_id));
        if self.pending.is_none() && sent {
            let pending = PendingChord {
                started_at: (self.now)(),
                decoded: vec![decoded],
                released: Vec::new(),
            };
            self.forward_pending(pending, actions);
        }
    }

    fn pending_timed_out(&self) -> bool {
        self.pending
            .as_ref()
            .zip(self.keymap.timeout)
            .is_some_and(|(pending, timeout)| {
                (self.now)().saturating_duration_since(pending.started_at) >= timeout
            })
    }

    fn resolve_pending(&mut self, actions: &mut Vec<RuntimeAction>, force_timeout: bool) {
        while let Some(pending) = &self.pending {
            let strokes: Vec<KeyStroke> = pending
                .decoded
                .iter()
                .map(DecodedStroke::bound_as)
                .collect();

            if self.scroll_mode {
                let exact_scroll = self.keymap.exact_scroll_action(&strokes);
                let longer_scroll = self.keymap.has_longer_scroll_match(&strokes);
                let any_scroll_prefix = self.keymap.has_any_scroll_prefix(&strokes);
                if let Some(action) = exact_scroll {
                    if longer_scroll && !force_timeout {
                        break;
                    }
                    self.emit(action, actions);
                    self.pending = None;
                    continue;
                }

                if any_scroll_prefix && !force_timeout {
                    break;
                }
            }

            let active_mode = self.active_mode.as_deref();
            let exact = active_mode.map_or_else(
                || self.keymap.exact_action(&strokes),
                |mode_id| self.keymap.exact_action_for_mode(mode_id, &strokes),
            );
            let longer = active_mode.map_or_else(
                || self.keymap.has_longer_match(&strokes),
                |mode_id| self.keymap.has_longer_match_for_mode(mode_id, &strokes),
            );
            let any_prefix = active_mode.map_or_else(
                || self.keymap.has_any_prefix(&strokes),
                |mode_id| self.keymap.has_any_prefix_for_mode(mode_id, &strokes),
            );

            if let Some(action) = exact {
                if longer && !force_timeout {
                    break;
                }
                self.emit(action, actions);
                self.pending = None;
                continue;
            }

            if any_prefix && !force_timeout {
                break;
            }

            let doubled_prefix =
                active_mode.is_some_and(|mode_id| self.keymap.is_doubled_prefix(mode_id, &strokes));
            if doubled_prefix && let Some(mut pending) = self.pending.take() {
                // The pane gets the second press, as if the first had never been.
                pending.decoded.remove(0);
                pending.released = releases_after(pending.released, 1);
                self.forward_pending(pending, actions);
                break;
            }

            let pending_len = strokes.len();
            if let Some((matched_len, action)) =
                self.best_exact_prefix_len(active_mode, pending_len.saturating_sub(1))
            {
                let remainder = self.consume_prefix(matched_len);
                self.emit(action, actions);
                if remainder.is_empty() {
                    self.pending = None;
                    continue;
                }
                let released = self
                    .pending
                    .take()
                    .map_or_default(|pending| releases_after(pending.released, matched_len));
                self.pending = Some(PendingChord {
                    started_at: (self.now)(),
                    decoded: remainder,
                    released,
                });
                continue;
            }

            let passthrough =
                active_mode.is_none_or(|mode_id| self.keymap.mode_passthrough(mode_id));
            if let Some(pending) = self.pending.take()
                && passthrough
            {
                self.forward_pending(pending, actions);
            }
            break;
        }
    }

    fn best_exact_prefix_len(
        &self,
        active_mode: Option<&str>,
        max_len: usize,
    ) -> Option<(usize, RuntimeAction)> {
        let pending = self.pending.as_ref()?;
        let strokes: Vec<KeyStroke> = pending
            .decoded
            .iter()
            .map(DecodedStroke::bound_as)
            .collect();
        for len in (1..=max_len).rev() {
            let strokes = &strokes[..len];
            let action = active_mode.map_or_else(
                || self.keymap.exact_action(strokes),
                |mode_id| self.keymap.exact_action_for_mode(mode_id, strokes),
            );
            if let Some(action) = action {
                return Some((len, action));
            }
        }
        None
    }

    fn consume_prefix(&mut self, len: usize) -> Vec<DecodedStroke> {
        let Some(pending) = &mut self.pending else {
            return Vec::new();
        };

        if len >= pending.decoded.len() {
            return Vec::new();
        }

        pending.decoded.split_off(len)
    }

    /// Emit a binding's action. The keys after it, even of the same event, are read in the mode
    /// it leads to.
    fn emit(&mut self, action: RuntimeAction, actions: &mut Vec<RuntimeAction>) {
        match &action {
            RuntimeAction::EnterScrollMode => self.scroll_mode = true,
            RuntimeAction::ExitScrollMode | RuntimeAction::ConfirmScrollback => {
                self.scroll_mode = false;
            }
            RuntimeAction::EnterMode(mode_id) => {
                self.active_mode = Some(canonical_mode_id(mode_id));
            }
            _ => {}
        }
        actions.push(action);
    }

    #[must_use]
    pub fn active_mode_id(&self) -> Option<&str> {
        self.active_mode.as_deref()
    }

    #[must_use]
    pub const fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    pub fn replace_keymap(&mut self, keymap: Keymap) {
        let active_mode = keymap.initial_mode.clone();
        self.keymap = keymap;
        self.active_mode = active_mode;
        self.pending = None;
    }

    pub(crate) const fn set_scroll_mode(&mut self, enabled: bool) {
        self.scroll_mode = enabled;
    }

    /// The focused pane's input modes: cursor and keypad modes, and the kitty keyboard flags
    /// its program pushed (0 keeps the legacy encoding). Keys held in it are forgotten once it
    /// stops asking for releases.
    pub(crate) fn set_pane_input_mode(
        &mut self,
        application_cursor: bool,
        application_keypad: bool,
        keyboard_flags: u8,
    ) {
        self.key_encoding_modes = KeyEncodingModes {
            application_cursor,
            application_keypad,
        };
        self.keyboard_flags = keyboard_flags;
        if keyboard_flags & bmux_keyboard::encode::flags::REPORT_EVENT_TYPES == 0 {
            self.held.clear();
            self.held_alone.clear();
        }
    }
}

// ============================================================================
// Public helpers
// ============================================================================

/// Parse a runtime action name string into a [`RuntimeAction`].
///
/// # Errors
///
/// Returns an error if the action name is not recognized.
pub fn parse_runtime_action_name(value: &str) -> Result<RuntimeAction> {
    Ok(parse_action(value)?)
}

/// Parse a key chord string into a sequence of keystrokes.
///
/// # Errors
///
/// Returns an error if the chord string contains an unrecognized key name or
/// invalid modifier syntax.
pub fn parse_key_chord(value: &str) -> Result<Vec<KeyStroke>> {
    parse_chord(value)
}

// ============================================================================
// Internal helpers
// ============================================================================

/// The releases left when a chord's first `taken` keys are gone: theirs are dropped, the rest
/// stay with the keys still pending, counted from them.
fn releases_after(
    released: Vec<(usize, DecodedStroke)>,
    taken: usize,
) -> Vec<(usize, DecodedStroke)> {
    released
        .into_iter()
        .filter(|(after, _)| *after > taken)
        .map(|(after, release)| (after - taken, release))
        .collect()
}

fn validate_no_duplicate_chords(bindings: &[KeyBinding], scope: &str) -> Result<()> {
    for i in 0..bindings.len() {
        for j in (i + 1)..bindings.len() {
            if bindings[i].chord == bindings[j].chord {
                bail!("duplicate {scope} key binding chord detected");
            }
        }
    }
    Ok(())
}

fn canonical_mode_id(mode_id: &str) -> String {
    mode_id.trim().to_ascii_lowercase()
}

/// `strokes` in binding notation, the form parsed chords take, so a binding
/// such as `shift+j` matches Shift+J whether it arrives as `j` or `J`.
fn binding_notation(strokes: &[KeyStroke]) -> Vec<KeyStroke> {
    strokes.iter().map(|stroke| stroke.binding()).collect()
}

fn find_exact(bindings: &[KeyBinding], strokes: &[KeyStroke]) -> Option<RuntimeAction> {
    let strokes = binding_notation(strokes);
    bindings
        .iter()
        .find(|binding| binding.chord == strokes)
        .map(|binding| binding.action.clone())
}

fn push_active_bindings(
    entries: &mut Vec<ActiveKeyBinding>,
    occupied_chords: &mut BTreeSet<Vec<KeyStroke>>,
    scope: &str,
    bindings: &[KeyBinding],
) {
    for binding in bindings {
        if !occupied_chords.insert(binding.chord.clone()) {
            continue;
        }
        entries.push(ActiveKeyBinding {
            scope: scope.to_string(),
            chord: display_chord(&binding.chord),
            action: binding.action.clone(),
            action_name: action_to_config_name(&binding.action),
        });
    }
}

#[must_use]
pub fn primary_binding_for_sets<const N: usize>(
    action: &RuntimeAction,
    binding_sets: [(u8, &[KeyBinding]); N],
) -> Option<String> {
    let mut best: Option<(usize, u8, String)> = None;

    for (scope_rank, bindings) in binding_sets {
        for binding in bindings {
            if &binding.action != action {
                continue;
            }

            let display = display_chord(&binding.chord);
            let candidate = (binding.chord.len(), scope_rank, display);
            if best.as_ref().is_none_or(|current| candidate < *current) {
                best = Some(candidate);
            }
        }
    }

    best.map(|(_, _, display)| display)
}

/// The key a terminal without the kitty keyboard protocol sends for Ctrl with the digit or symbol
/// `stroke`, when that is another one.
fn legacy_alias(stroke: KeyStroke) -> Option<KeyStroke> {
    let symbol =
        matches!(stroke.key, KeyCode::Char(ch) if ch.is_ascii_digit() || ch.is_ascii_punctuation());
    if !symbol || !stroke.modifiers.ctrl {
        return None;
    }
    let bytes = bmux_keyboard::legacy::encode(&stroke)?;
    let (alt, byte) = match bytes[..] {
        [byte] => (false, byte),
        [0x1b, byte] => (true, byte),
        _ => return None,
    };
    let (mut arrives, _) = bmux_keyboard::legacy::decode_single(byte);
    arrives.modifiers.alt |= alt;
    (arrives != stroke).then_some(arrives)
}

fn has_any_prefix(bindings: &[KeyBinding], strokes: &[KeyStroke]) -> bool {
    let strokes = binding_notation(strokes);
    bindings
        .iter()
        .any(|binding| binding.chord.starts_with(&strokes))
}

fn has_longer_prefix(bindings: &[KeyBinding], strokes: &[KeyStroke]) -> bool {
    let strokes = binding_notation(strokes);
    let strokes = strokes.as_slice();
    bindings
        .iter()
        .any(|binding| binding.chord.len() > strokes.len() && binding.chord.starts_with(strokes))
}

#[must_use]
pub fn find_overlaps(bindings: &[KeyBinding], label: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    for i in 0..bindings.len() {
        for j in (i + 1)..bindings.len() {
            let a = &bindings[i].chord;
            let b = &bindings[j].chord;
            if a.len() < b.len() && b.starts_with(a) {
                warnings.push(format!(
                    "{label} '{}' is prefix of '{}'",
                    chord_to_string(a),
                    chord_to_string(b)
                ));
            }
            if b.len() < a.len() && a.starts_with(b) {
                warnings.push(format!(
                    "{label} '{}' is prefix of '{}'",
                    chord_to_string(b),
                    chord_to_string(a)
                ));
            }
        }
    }
    warnings
}

/// Canonicalize a chord string by parsing and re-serializing it.
///
/// This normalizes aliases (e.g. `"left"` -> `"arrow_left"`, `"esc"` -> `"escape"`)
/// so that two strings representing the same keystroke produce the same canonical key.
/// Returns the original string unchanged if parsing fails.
#[must_use]
pub fn canonical_chord_key(chord_str: &str) -> String {
    parse_chord(chord_str).map_or_else(
        |_| chord_str.to_string(),
        |strokes| chord_to_string(&strokes),
    )
}

#[must_use]
pub fn chord_to_string(chord: &[KeyStroke]) -> String {
    chord
        .iter()
        .map(stroke_to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

#[must_use]
pub fn display_chord(chord: &[KeyStroke]) -> String {
    chord
        .iter()
        .map(display_stroke)
        .collect::<Vec<_>>()
        .join(" ")
}

#[must_use]
const fn super_modifier_display_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Command"
    }
    #[cfg(target_os = "windows")]
    {
        "Win"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "Super"
    }
}

#[must_use]
pub fn display_stroke(stroke: &KeyStroke) -> String {
    let uppercase_shift_char = matches!(stroke.key, KeyCode::Char(c) if c.is_ascii_alphabetic())
        && stroke.modifiers.shift
        && !stroke.modifiers.ctrl
        && !stroke.modifiers.alt
        && !stroke.modifiers.super_key
        && !stroke.modifiers.hyper
        && !stroke.modifiers.meta;
    let uppercase_modified_char = matches!(stroke.key, KeyCode::Char(c) if c.is_ascii_alphabetic())
        && (stroke.modifiers.ctrl
            || stroke.modifiers.alt
            || stroke.modifiers.super_key
            || stroke.modifiers.hyper
            || stroke.modifiers.meta);

    let mut parts = Vec::new();
    if stroke.modifiers.ctrl {
        parts.push("Ctrl".to_string());
    }
    if stroke.modifiers.alt {
        parts.push("Alt".to_string());
    }
    if stroke.modifiers.super_key {
        parts.push(super_modifier_display_name().to_string());
    }
    if stroke.modifiers.hyper {
        parts.push("Hyper".to_string());
    }
    if stroke.modifiers.meta {
        parts.push("Meta".to_string());
    }
    if stroke.modifiers.shift && !uppercase_shift_char {
        parts.push("Shift".to_string());
    }

    let key = match stroke.key {
        KeyCode::Char('+') => "+".to_string(),
        KeyCode::Char('-') => "-".to_string(),
        KeyCode::Char(c) if uppercase_shift_char || uppercase_modified_char => {
            c.to_ascii_uppercase().to_string()
        }
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Enter => "Enter".to_string(),
        KeyCode::Escape => "Esc".to_string(),
        KeyCode::Tab => "Tab".to_string(),
        KeyCode::Backspace => "Backspace".to_string(),
        KeyCode::Space => "Space".to_string(),
        KeyCode::Up => "Up".to_string(),
        KeyCode::Down => "Down".to_string(),
        KeyCode::Left => "Left".to_string(),
        KeyCode::Right => "Right".to_string(),
        KeyCode::Home => "Home".to_string(),
        KeyCode::End => "End".to_string(),
        KeyCode::PageUp => "PgUp".to_string(),
        KeyCode::PageDown => "PgDn".to_string(),
        KeyCode::Insert => "Insert".to_string(),
        KeyCode::Delete => "Delete".to_string(),
        KeyCode::F(n) => format!("F{n}"),
    };
    parts.push(key);
    parts.join("-")
}

#[must_use]
pub fn stroke_to_string(stroke: &KeyStroke) -> String {
    let stroke = stroke.binding();
    let mut parts = Vec::new();
    if stroke.modifiers.ctrl {
        parts.push("ctrl".to_string());
    }
    if stroke.modifiers.alt {
        parts.push("alt".to_string());
    }
    if stroke.modifiers.shift {
        parts.push("shift".to_string());
    }
    if stroke.modifiers.super_key {
        parts.push("super".to_string());
    }
    if stroke.modifiers.hyper {
        parts.push("hyper".to_string());
    }
    if stroke.modifiers.meta {
        parts.push("meta".to_string());
    }

    let key = match stroke.key {
        KeyCode::Char('+') => "plus".to_string(),
        KeyCode::Char('-') => "minus".to_string(),
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Enter => "enter".to_string(),
        KeyCode::Escape => "escape".to_string(),
        KeyCode::Tab => "tab".to_string(),
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::Space => "space".to_string(),
        KeyCode::Up => "arrow_up".to_string(),
        KeyCode::Down => "arrow_down".to_string(),
        KeyCode::Left => "arrow_left".to_string(),
        KeyCode::Right => "arrow_right".to_string(),
        KeyCode::Home => "home".to_string(),
        KeyCode::End => "end".to_string(),
        KeyCode::PageUp => "page_up".to_string(),
        KeyCode::PageDown => "page_down".to_string(),
        KeyCode::Insert => "insert".to_string(),
        KeyCode::Delete => "delete".to_string(),
        KeyCode::F(n) => format!("f{n}"),
    };
    parts.push(key);
    parts.join("+")
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::{InputEvent, InputProcessor, Keymap, RuntimeAction, action_to_config_name};
    use bmux_terminal::event::{
        Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers,
    };
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::time::Duration;
    use switchy_time::Instant;

    thread_local! {
        /// This test's manual clock: chord timeouts expire only when a test
        /// advances it, never because the machine was slow between keys.
        static MANUAL_NOW: Cell<Option<Instant>> = const { Cell::new(None) };
    }

    fn manual_now() -> Instant {
        MANUAL_NOW.with(|now| {
            let at = now.get().unwrap_or_else(Instant::now);
            now.set(Some(at));
            at
        })
    }

    fn advance_clock(by: Duration) {
        let next = manual_now() + by;
        MANUAL_NOW.with(|now| now.set(Some(next)));
    }

    fn key_event(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
            alternates: bmux_terminal::event::KeyAlternates::default(),
        })
    }

    fn runtime_bindings(pairs: &[(&str, RuntimeAction)]) -> BTreeMap<String, String> {
        action_bindings(pairs)
    }

    fn global_bindings(pairs: &[(&str, RuntimeAction)]) -> BTreeMap<String, String> {
        action_bindings(pairs)
    }

    fn action_bindings(pairs: &[(&str, RuntimeAction)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, action)| ((*key).to_string(), action_to_config_name(action)))
            .collect()
    }

    fn focus_action(direction: &str) -> RuntimeAction {
        RuntimeAction::PluginCommand {
            plugin_id: "bmux.tabs".to_string(),
            command_name: "focus-pane-in-direction".to_string(),
            args: vec!["--direction".to_string(), direction.to_string()],
        }
    }

    fn resize_action(direction: &str) -> RuntimeAction {
        RuntimeAction::PluginCommand {
            plugin_id: "bmux.tabs".to_string(),
            command_name: "resize-pane".to_string(),
            args: vec!["--direction".to_string(), direction.to_string()],
        }
    }

    fn modal_mode(
        label: &str,
        passthrough: bool,
        pairs: &[(&str, RuntimeAction)],
    ) -> super::ModalModeConfig {
        super::ModalModeConfig {
            label: label.to_string(),
            passthrough,
            bindings: action_bindings(pairs),
        }
    }

    // Helper: create a processor with enhanced=false (legacy mode) for backward compat tests.
    fn new_processor(keymap: Keymap) -> InputProcessor {
        InputProcessor::new(keymap, false).with_clock(manual_now)
    }

    #[test]
    fn active_bindings_for_state_include_global_and_current_mode() {
        let modes = BTreeMap::from([(
            "normal".to_string(),
            modal_mode("NORMAL", false, &[("q", RuntimeAction::Quit)]),
        )]);
        let global = global_bindings(&[("ctrl+p", RuntimeAction::ShowHelp)]);
        let keymap = Keymap::from_modal_parts_with_scroll(
            Some(400),
            "normal",
            &modes,
            &global,
            &BTreeMap::new(),
        )
        .expect("valid keymap");

        let bindings = keymap.active_bindings_for_state(Some("normal"), false);

        assert!(bindings.iter().any(|binding| {
            binding.scope == "global"
                && binding.chord == "Ctrl-P"
                && binding.action_name == "show_help"
        }));
        assert!(bindings.iter().any(|binding| {
            binding.scope == "normal" && binding.chord == "q" && binding.action_name == "quit"
        }));
    }

    #[test]
    fn active_bindings_for_state_uses_highest_precedence_chord() {
        let modes = BTreeMap::from([(
            "normal".to_string(),
            modal_mode("NORMAL", false, &[("q", RuntimeAction::Quit)]),
        )]);
        let global = global_bindings(&[("q", RuntimeAction::Detach)]);
        let keymap = Keymap::from_modal_parts_with_scroll(
            Some(400),
            "normal",
            &modes,
            &global,
            &BTreeMap::new(),
        )
        .expect("valid keymap");

        let bindings = keymap.active_bindings_for_state(Some("normal"), false);

        assert!(bindings.iter().any(|binding| {
            binding.scope == "global" && binding.chord == "q" && binding.action_name == "detach"
        }));
        assert!(!bindings.iter().any(|binding| {
            binding.scope == "normal" && binding.chord == "q" && binding.action_name == "quit"
        }));
    }

    #[test]
    fn active_bindings_for_state_prioritizes_scroll_bindings_when_scroll_active() {
        let modes = BTreeMap::from([(
            "normal".to_string(),
            modal_mode("NORMAL", false, &[("q", RuntimeAction::Quit)]),
        )]);
        let scroll = global_bindings(&[("q", RuntimeAction::ExitScrollMode)]);
        let keymap = Keymap::from_modal_parts_with_scroll(
            Some(400),
            "normal",
            &modes,
            &BTreeMap::new(),
            &scroll,
        )
        .expect("valid keymap");

        let bindings = keymap.active_bindings_for_state(Some("normal"), true);

        assert!(bindings.iter().any(|binding| {
            binding.scope == "scroll"
                && binding.chord == "q"
                && binding.action_name == "exit_scroll_mode"
        }));
        assert!(!bindings.iter().any(|binding| {
            binding.scope == "normal" && binding.chord == "q" && binding.action_name == "quit"
        }));
    }

    #[test]
    fn maps_default_prefix_commands() {
        let mut processor = new_processor(Keymap::default_runtime());
        let actions = processor.process_chunk(&[0x01, b'r']);
        assert_eq!(
            actions,
            vec![RuntimeAction::PluginCommand {
                plugin_id: "bmux.tabs".to_string(),
                command_name: "restart-pane".to_string(),
                args: Vec::new(),
            }]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'C']),
            vec![RuntimeAction::PluginCommand {
                plugin_id: "bmux.workspaces".to_string(),
                command_name: "new-session".to_string(),
                args: Vec::new(),
            }]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'd']),
            vec![RuntimeAction::Detach]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'q']),
            vec![RuntimeAction::Quit]
        );
    }

    #[test]
    fn shifted_bindings_match_typed_and_binding_notation() {
        use bmux_keyboard::{KeyCode as Code, KeyStroke, Modifiers};
        let keymap = Keymap::default_runtime();
        let shift = Modifiers {
            shift: true,
            ..Modifiers::NONE
        };
        let prefix = bmux_keyboard::parse_key_stroke("ctrl+a").unwrap();
        for letter in ['c', 'C'] {
            let chord = [prefix, KeyStroke::with_modifiers(Code::Char(letter), shift)];
            assert_eq!(
                keymap.exact_action(&chord),
                Some(RuntimeAction::PluginCommand {
                    plugin_id: "bmux.workspaces".to_string(),
                    command_name: "new-session".to_string(),
                    args: Vec::new(),
                }),
                "{letter}"
            );
            assert!(keymap.has_any_prefix(&chord[..1]));
        }
        assert_eq!(
            super::stroke_to_string(&KeyStroke::with_modifiers(Code::Char('G'), shift)),
            "shift+g"
        );
        assert_eq!(
            super::display_stroke(&KeyStroke::with_modifiers(Code::Char('G'), shift)),
            "G"
        );
    }

    #[test]
    fn primary_binding_displays_shifted_letter_as_uppercase() {
        let keymap = Keymap::default_runtime();
        let binding = keymap
            .primary_binding_for_action(&RuntimeAction::PluginCommand {
                plugin_id: "bmux.workspaces".to_string(),
                command_name: "new-session".to_string(),
                args: Vec::new(),
            })
            .expect("new-session should be bound by default");
        assert_eq!(binding, "Ctrl-A C");
    }

    #[test]
    fn primary_binding_prefers_global_when_length_ties() {
        let runtime = runtime_bindings(&[("w", RuntimeAction::ShowHelp)]);
        let global = global_bindings(&[("ctrl+b w", RuntimeAction::ShowHelp)]);

        let keymap =
            Keymap::from_parts("ctrl+a", Some(400), &runtime, &global).expect("valid keymap");
        let binding = keymap
            .primary_binding_for_action(&RuntimeAction::ShowHelp)
            .expect("show_help should be bound");
        assert_eq!(binding, "Ctrl-B w");
    }

    #[test]
    fn primary_binding_prefers_shortest_chord() {
        let runtime = runtime_bindings(&[("q", RuntimeAction::Quit), ("w q", RuntimeAction::Quit)]);

        let keymap = Keymap::from_parts("ctrl+a", Some(400), &runtime, &BTreeMap::new())
            .expect("valid keymap");
        let binding = keymap
            .primary_binding_for_action(&RuntimeAction::Quit)
            .expect("quit should be bound");
        assert_eq!(binding, "Ctrl-A q");
    }

    #[test]
    fn maps_default_scrollback_commands() {
        let mut processor = new_processor(Keymap::default_runtime());
        assert_eq!(
            processor.process_chunk(&[0x01, b'[']),
            vec![RuntimeAction::EnterScrollMode]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b']']),
            vec![RuntimeAction::ExitScrollMode]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x19]),
            vec![RuntimeAction::ScrollUpLine]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x05]),
            vec![RuntimeAction::ScrollDownLine]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x1b, b'[', b'5', b'~']),
            vec![RuntimeAction::ScrollUpPage]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x1b, b'[', b'6', b'~']),
            vec![RuntimeAction::ScrollDownPage]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'g']),
            vec![RuntimeAction::ScrollTop]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'G']),
            vec![RuntimeAction::ScrollBottom]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'v']),
            vec![RuntimeAction::BeginSelection]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'y']),
            vec![RuntimeAction::CopyScrollback]
        );
    }

    #[test]
    fn scroll_mode_accepts_unprefixed_navigation_keys() {
        let mut processor = new_processor(Keymap::default_runtime());

        assert_eq!(
            processor.process_chunk(&[0x01, b'[']),
            vec![RuntimeAction::EnterScrollMode]
        );
        assert_eq!(
            processor.process_chunk(&[0x1b, b'[', b'5', b'~']),
            vec![RuntimeAction::ScrollUpPage]
        );
        assert_eq!(
            processor.process_chunk(&[0x1b, b'[', b'A']),
            vec![RuntimeAction::MoveCursorUp]
        );
        assert_eq!(
            processor.process_chunk(&[0x1b, b'[', b'D']),
            vec![RuntimeAction::MoveCursorLeft]
        );
        assert_eq!(
            processor.process_chunk(&[0x1b, b'[', b'C']),
            vec![RuntimeAction::MoveCursorRight]
        );
        assert_eq!(
            processor.process_chunk(b"g"),
            vec![RuntimeAction::ScrollTop]
        );
        assert_eq!(
            processor.process_chunk(b"G"),
            vec![RuntimeAction::ScrollBottom]
        );
        assert_eq!(
            processor.process_chunk(b"v"),
            vec![RuntimeAction::BeginSelection]
        );
        assert_eq!(
            processor.process_chunk(b"h"),
            vec![RuntimeAction::MoveCursorLeft]
        );
        assert_eq!(
            processor.process_chunk(b"j"),
            vec![RuntimeAction::MoveCursorDown]
        );
        assert_eq!(
            processor.process_chunk(b"k"),
            vec![RuntimeAction::MoveCursorUp]
        );
        assert_eq!(
            processor.process_chunk(b"l"),
            vec![RuntimeAction::MoveCursorRight]
        );
        assert_eq!(
            processor.process_chunk(b"y"),
            vec![RuntimeAction::CopyScrollback]
        );
        assert_eq!(
            processor.process_chunk(&[0x1b]),
            vec![RuntimeAction::ExitScrollMode]
        );
    }

    #[test]
    fn maps_default_directional_focus_commands() {
        let mut processor = new_processor(Keymap::default_runtime());
        assert_eq!(
            processor.process_chunk(&[0x01, b'h']),
            vec![focus_action("left")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'j']),
            vec![focus_action("down")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'k']),
            vec![focus_action("up")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'l']),
            vec![focus_action("right")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x1b, b'[', b'D']),
            vec![focus_action("left")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x1b, b'[', b'C']),
            vec![focus_action("right")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x1b, b'[', b'A']),
            vec![focus_action("up")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x1b, b'[', b'B']),
            vec![focus_action("down")]
        );

        assert_eq!(
            processor.process_chunk(&[0x01, b'H']),
            vec![resize_action("left")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'L']),
            vec![resize_action("right")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'K']),
            vec![resize_action("up")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'J']),
            vec![resize_action("down")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x1b, b'[', b'1', b';', b'2', b'D']),
            vec![resize_action("left")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x1b, b'[', b'1', b';', b'2', b'C']),
            vec![resize_action("right")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x1b, b'[', b'1', b';', b'2', b'A']),
            vec![resize_action("up")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, 0x1b, b'[', b'1', b';', b'2', b'B']),
            vec![resize_action("down")]
        );
    }

    #[test]
    fn supports_literal_alias_plus_minus() {
        let runtime = runtime_bindings(&[
            ("+", resize_action("increase")),
            ("minus", resize_action("decrease")),
        ]);
        let keymap = Keymap::from_parts("ctrl+a", Some(400), &runtime, &BTreeMap::new())
            .expect("valid keymap");

        let mut processor = new_processor(keymap);
        assert_eq!(
            processor.process_chunk(&[0x01, b'+']),
            vec![resize_action("increase")]
        );
        assert_eq!(
            processor.process_chunk(&[0x01, b'-']),
            vec![resize_action("decrease")]
        );
    }

    #[test]
    fn supports_configurable_prefix() {
        let runtime = runtime_bindings(&[("o", focus_action("next"))]);
        let keymap = Keymap::from_parts("ctrl+b", Some(400), &runtime, &BTreeMap::new())
            .expect("valid keymap");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_chunk(&[0x02, b'o']),
            vec![focus_action("next")]
        );
    }

    #[test]
    fn longest_match_wins_with_timeout() {
        let runtime = runtime_bindings(&[
            ("w", RuntimeAction::ShowHelp),
            ("w o", focus_action("next")),
        ]);
        let keymap = Keymap::from_parts("ctrl+a", Some(80), &runtime, &BTreeMap::new())
            .expect("valid keymap");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_chunk(&[0x01, b'w']),
            [] as [bmux_keybind::RuntimeAction; 0]
        );
        assert_eq!(processor.process_chunk(b"o"), vec![focus_action("next")]);
    }

    #[test]
    fn timeout_falls_back_to_shorter_match() {
        let runtime = runtime_bindings(&[
            ("w", RuntimeAction::ShowHelp),
            ("w o", focus_action("next")),
        ]);
        let keymap = Keymap::from_parts("ctrl+a", Some(50), &runtime, &BTreeMap::new())
            .expect("valid keymap");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_chunk(&[0x01, b'w']),
            [] as [bmux_keybind::RuntimeAction; 0]
        );
        advance_clock(Duration::from_millis(70));
        assert_eq!(processor.process_chunk(&[]), vec![RuntimeAction::ShowHelp]);
    }

    #[test]
    fn indefinite_timeout_keeps_waiting_for_longer_match() {
        let runtime = runtime_bindings(&[
            ("w", RuntimeAction::ShowHelp),
            ("w o", focus_action("next")),
        ]);
        let keymap =
            Keymap::from_parts("ctrl+a", None, &runtime, &BTreeMap::new()).expect("valid keymap");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_chunk(&[0x01, b'w']),
            [] as [bmux_keybind::RuntimeAction; 0]
        );
        advance_clock(Duration::from_millis(70));
        assert_eq!(
            processor.process_chunk(&[]),
            [] as [bmux_keybind::RuntimeAction; 0]
        );
        assert_eq!(processor.process_chunk(b"o"), vec![focus_action("next")]);
    }

    #[test]
    fn indefinite_timeout_falls_back_when_next_key_breaks_longer_match() {
        let runtime = runtime_bindings(&[
            ("w", RuntimeAction::ShowHelp),
            ("w o", focus_action("next")),
        ]);
        let keymap =
            Keymap::from_parts("ctrl+a", None, &runtime, &BTreeMap::new()).expect("valid keymap");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_chunk(&[0x01, b'w']),
            [] as [bmux_keybind::RuntimeAction; 0]
        );
        assert_eq!(
            processor.process_chunk(b"x"),
            vec![
                RuntimeAction::ShowHelp,
                RuntimeAction::ForwardToPane(vec![b'x'])
            ]
        );
    }

    #[test]
    fn terminal_event_timeout_falls_back_to_shorter_match() {
        let runtime = runtime_bindings(&[
            ("w", RuntimeAction::ShowHelp),
            ("w o", focus_action("next")),
        ]);
        let keymap = Keymap::from_parts("ctrl+a", Some(50), &runtime, &BTreeMap::new())
            .expect("valid keymap");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            Vec::<RuntimeAction>::new()
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('w'), KeyModifiers::NONE)),
            Vec::<RuntimeAction>::new()
        );
        advance_clock(Duration::from_millis(70));
        assert_eq!(
            processor.process_terminal_event(Event::FocusGained),
            vec![RuntimeAction::ShowHelp]
        );
    }

    #[test]
    fn global_binding_works_without_prefix() {
        let global = global_bindings(&[("ctrl+q", RuntimeAction::Quit)]);
        let keymap = Keymap::from_parts("ctrl+a", Some(400), &BTreeMap::new(), &global)
            .expect("valid keymap");
        let mut processor = new_processor(keymap);

        assert_eq!(processor.process_chunk(&[0x11]), vec![RuntimeAction::Quit]);
    }

    #[test]
    fn global_precedence_over_runtime() {
        let global = global_bindings(&[("ctrl+a o", RuntimeAction::Quit)]);
        let runtime = runtime_bindings(&[("o", focus_action("next"))]);

        let keymap =
            Keymap::from_parts("ctrl+a", Some(400), &runtime, &global).expect("valid keymap");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_chunk(&[0x01, b'o']),
            vec![RuntimeAction::Quit]
        );
    }

    #[test]
    fn forwards_unmatched_bytes() {
        let mut processor = new_processor(Keymap::default_runtime());
        assert_eq!(
            processor.process_chunk(b"hi"),
            vec![
                RuntimeAction::ForwardToPane(vec![b'h']),
                RuntimeAction::ForwardToPane(vec![b'i'])
            ]
        );
    }

    #[test]
    fn raw_bytes_events_bypass_keymap_matching() {
        let mut processor = new_processor(Keymap::default_runtime());
        let actions = processor.process_input_events(vec![InputEvent::RawBytes(vec![0x01, b'o'])]);
        assert_eq!(
            actions,
            vec![RuntimeAction::ForwardToPane(vec![0x01, b'o'])]
        );
    }

    #[test]
    fn terminal_event_adapter_encodes_ctrl_characters() {
        let mut processor = new_processor(Keymap::default_runtime());
        let event = key_event(KeyCode::Char('c'), KeyModifiers::CONTROL);

        assert_eq!(
            processor.process_terminal_event(event),
            vec![RuntimeAction::ForwardToPane(vec![0x03])]
        );
    }

    #[test]
    fn terminal_event_adapter_encodes_arrow_sequences() {
        let mut processor = new_processor(Keymap::default_runtime());
        let event = key_event(KeyCode::Up, KeyModifiers::NONE);

        assert_eq!(
            processor.process_terminal_event(event),
            vec![RuntimeAction::ForwardToPane(vec![0x1b, b'[', b'A'])]
        );
    }

    #[test]
    fn terminal_event_adapter_respects_application_cursor_mode() {
        let mut processor = new_processor(Keymap::default_runtime());
        processor.set_pane_input_mode(true, false, 0);
        let event = key_event(KeyCode::Up, KeyModifiers::NONE);

        assert_eq!(
            processor.process_terminal_event(event),
            vec![RuntimeAction::ForwardToPane(vec![0x1b, b'O', b'A'])]
        );
    }

    #[test]
    fn terminal_event_adapter_encodes_shift_arrow_sequences() {
        let mut processor = new_processor(Keymap::default_runtime());
        let event = key_event(KeyCode::Left, KeyModifiers::SHIFT);

        assert_eq!(
            processor.process_terminal_event(event),
            vec![RuntimeAction::ForwardToPane(vec![
                0x1b, b'[', b'1', b';', b'2', b'D'
            ])]
        );
    }

    #[test]
    fn terminal_events_drive_scroll_mode_navigation() {
        let mut processor = new_processor(Keymap::default_runtime());

        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            Vec::<RuntimeAction>::new()
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('['), KeyModifiers::NONE)),
            vec![RuntimeAction::EnterScrollMode]
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::PageUp, KeyModifiers::NONE)),
            vec![RuntimeAction::ScrollUpPage]
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Up, KeyModifiers::NONE)),
            vec![RuntimeAction::MoveCursorUp]
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('G'), KeyModifiers::SHIFT)),
            vec![RuntimeAction::ScrollBottom]
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Esc, KeyModifiers::NONE)),
            vec![RuntimeAction::ExitScrollMode]
        );
    }

    #[test]
    fn scroll_mode_keeps_prefix_pane_shortcuts() {
        let mut processor = new_processor(Keymap::default_runtime());

        let _ =
            processor.process_terminal_event(key_event(KeyCode::Char('a'), KeyModifiers::CONTROL));
        let _ = processor.process_terminal_event(key_event(KeyCode::Char('['), KeyModifiers::NONE));

        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            Vec::<RuntimeAction>::new()
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('o'), KeyModifiers::NONE)),
            vec![focus_action("next")]
        );

        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('h'), KeyModifiers::NONE)),
            vec![RuntimeAction::MoveCursorLeft]
        );
    }

    #[test]
    fn scroll_mode_keeps_unbound_keys_from_the_pane_until_it_is_left() {
        let press = |code, modifiers| key_event(code, modifiers);
        let mut processor = new_processor(Keymap::default_runtime());
        processor.set_scroll_mode(true);
        for (code, modifiers) in [
            (KeyCode::Char('x'), KeyModifiers::NONE),
            (KeyCode::Char(';'), KeyModifiers::NONE),
            (KeyCode::Tab, KeyModifiers::NONE),
        ] {
            assert_eq!(
                processor.process_terminal_event(press(code, modifiers)),
                Vec::<RuntimeAction>::new(),
                "{code:?}"
            );
            assert!(processor.take_kept_from_pane(), "{code:?}");
        }
        for (code, modifiers, action) in [
            (
                'd',
                KeyModifiers::CONTROL,
                RuntimeAction::ScrollDownHalfPage,
            ),
            ('u', KeyModifiers::CONTROL, RuntimeAction::ScrollUpHalfPage),
            ('f', KeyModifiers::CONTROL, RuntimeAction::ScrollDownPage),
            ('0', KeyModifiers::NONE, RuntimeAction::MoveCursorLineStart),
            ('$', KeyModifiers::SHIFT, RuntimeAction::MoveCursorLineEnd),
        ] {
            assert_eq!(
                processor.process_terminal_event(press(KeyCode::Char(code), modifiers)),
                vec![action]
            );
            assert!(!processor.take_kept_from_pane());
        }
        // A prefix no binding follows is kept with the key that broke it.
        let ctrl_a = press(KeyCode::Char('a'), KeyModifiers::CONTROL);
        let _ = processor.process_terminal_event(ctrl_a);
        assert_eq!(
            processor.process_terminal_event(press(KeyCode::Char(';'), KeyModifiers::NONE)),
            Vec::<RuntimeAction>::new()
        );
        assert!(processor.take_kept_from_pane());

        assert_eq!(
            processor.process_terminal_event(press(KeyCode::Esc, KeyModifiers::NONE)),
            vec![RuntimeAction::ExitScrollMode]
        );
        assert_eq!(
            forwarded(
                processor.process_terminal_event(press(KeyCode::Char('d'), KeyModifiers::CONTROL))
            ),
            b"\x04"
        );
        assert!(!processor.take_kept_from_pane());
    }

    /// A pane gets the release of a key it holds, though scroll mode came in between, and no
    /// release of a press scroll mode kept from it, though scroll mode ended in between.
    #[test]
    fn releases_match_presses_across_scroll_mode() {
        use bmux_terminal::event::ModifierKeyCode;
        let mut processor = kitty_processor(0b1011);
        let shift = KeyCode::Modifier(ModifierKeyCode::LeftShift);
        let send = |processor: &mut InputProcessor, code, kind| {
            forwarded(processor.process_terminal_event(key_with_kind(code, kind)))
        };
        for code in [KeyCode::Char('r'), shift] {
            assert_ne!(send(&mut processor, code, KeyEventKind::Press), b"");
        }
        processor.set_scroll_mode(true);
        assert_eq!(
            send(&mut processor, KeyCode::Char('r'), KeyEventKind::Repeat),
            b""
        );
        for code in [KeyCode::Char('r'), shift] {
            assert_ne!(send(&mut processor, code, KeyEventKind::Release), b"");
        }
        for code in [KeyCode::Char('x'), shift] {
            assert_eq!(send(&mut processor, code, KeyEventKind::Press), b"");
        }
        processor.set_scroll_mode(false);
        for code in [KeyCode::Char('x'), shift] {
            assert_eq!(send(&mut processor, code, KeyEventKind::Release), b"");
        }
    }

    /// Shift goes down while `2` is held and scroll mode comes in: its release says `@`.
    #[test]
    fn a_release_finds_its_press_across_scroll_mode_though_shift_changed() {
        let mut processor = kitty_processor(0b1011);
        let two = |ch, modifiers, kind| {
            let mut key = KeyEvent::new_with_kind(KeyCode::Char(ch), modifiers, kind);
            key.alternates.unshifted = Some('2');
            key.alternates.shift = ch == '@';
            Event::Key(key)
        };
        let press = two('2', KeyModifiers::NONE, KeyEventKind::Press);
        let release = two('@', KeyModifiers::SHIFT, KeyEventKind::Release);

        assert_ne!(
            forwarded(processor.process_terminal_event(press.clone())),
            b""
        );
        processor.set_scroll_mode(true);
        assert!(matches!(
            processor.process_terminal_event(release.clone())[..],
            [RuntimeAction::ForwardUntyped(_)]
        ));

        assert_eq!(processor.process_terminal_event(press), vec![]);
        processor.set_scroll_mode(false);
        assert_eq!(processor.process_terminal_event(release), vec![]);
    }

    /// A binding that waited for a longer one applies before the key that follows it.
    #[test]
    fn a_key_after_a_timed_out_scroll_binding_is_read_in_the_new_mode() {
        let runtime = runtime_bindings(&[
            ("w", RuntimeAction::EnterScrollMode),
            ("w o", focus_action("next")),
        ]);
        let keymap = Keymap::from_parts("ctrl+a", Some(50), &runtime, &BTreeMap::new())
            .expect("valid keymap");
        let mut processor = new_processor(keymap);
        let _ =
            processor.process_terminal_event(key_event(KeyCode::Char('a'), KeyModifiers::CONTROL));
        let _ = processor.process_terminal_event(key_event(KeyCode::Char('w'), KeyModifiers::NONE));
        advance_clock(Duration::from_millis(70));
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('x'), KeyModifiers::NONE)),
            vec![RuntimeAction::EnterScrollMode]
        );
        assert!(processor.take_kept_from_pane());
    }

    /// Enter leaves scroll mode: what follows it before the attachment says so is the pane's.
    #[test]
    fn a_key_right_after_the_one_that_confirms_is_typed() {
        let confirm = global_bindings(&[("enter", RuntimeAction::ConfirmScrollback)]);
        let keymap = Keymap::from_parts_with_scroll(
            "ctrl+a",
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &confirm,
        )
        .expect("valid keymap");
        let mut processor = new_processor(keymap);
        processor.set_scroll_mode(true);
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Enter, KeyModifiers::NONE)),
            vec![RuntimeAction::ConfirmScrollback]
        );
        assert!(matches!(
            processor.process_terminal_event(key_event(KeyCode::Char('x'), KeyModifiers::NONE))[..],
            [RuntimeAction::ForwardToPane(_)]
        ));
    }

    #[test]
    fn terminal_event_symbol_split_bindings_work() {
        let mut processor = new_processor(Keymap::default_runtime());

        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            Vec::<RuntimeAction>::new()
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('%'), KeyModifiers::SHIFT)),
            vec![RuntimeAction::PluginCommand {
                plugin_id: "bmux.tabs".to_string(),
                command_name: "split-pane".to_string(),
                args: vec!["--direction".to_string(), "vertical".to_string()],
            }]
        );

        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            Vec::<RuntimeAction>::new()
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('"'), KeyModifiers::SHIFT)),
            vec![RuntimeAction::PluginCommand {
                plugin_id: "bmux.tabs".to_string(),
                command_name: "split-pane".to_string(),
                args: vec!["--direction".to_string(), "horizontal".to_string()],
            }]
        );
    }

    #[test]
    fn terminal_backtab_forwards_legacy_shift_tab_sequence() {
        let modes = BTreeMap::from([("insert".to_string(), modal_mode("INSERT", true, &[]))]);
        let keymap = Keymap::from_modal_parts_with_scroll(
            Some(250),
            "insert",
            &modes,
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .expect("modal keymap should parse");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::BackTab, KeyModifiers::NONE)),
            vec![RuntimeAction::ForwardToPane(b"\x1b[Z".to_vec())]
        );
    }

    #[test]
    fn keybinding_parser_preserves_command_like_modifiers() {
        assert_eq!(super::canonical_chord_key("cmd+c"), "super+c");
        assert_eq!(super::canonical_chord_key("command+c"), "super+c");
        assert_eq!(super::canonical_chord_key("win+c"), "super+c");
        assert_eq!(super::canonical_chord_key("windows+c"), "super+c");
        assert_eq!(super::canonical_chord_key("meta+c"), "meta+c");
        assert_eq!(super::canonical_chord_key("hyper+c"), "hyper+c");
    }

    #[test]
    fn command_like_modified_char_does_not_match_plain_normal_mode_binding() {
        let new_tab = RuntimeAction::PluginCommand {
            plugin_id: "bmux.tabs".to_string(),
            command_name: "new-tab".to_string(),
            args: vec![],
        };
        let modes = BTreeMap::from([(
            "normal".to_string(),
            modal_mode("NORMAL", false, &[("c", new_tab.clone())]),
        )]);
        let keymap = Keymap::from_modal_parts_with_scroll(
            Some(250),
            "normal",
            &modes,
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .expect("modal keymap should parse");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('c'), KeyModifiers::NONE)),
            vec![new_tab]
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('c'), KeyModifiers::SUPER)),
            Vec::<RuntimeAction>::new()
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('c'), KeyModifiers::META)),
            Vec::<RuntimeAction>::new()
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('c'), KeyModifiers::HYPER)),
            Vec::<RuntimeAction>::new()
        );
    }

    #[test]
    fn command_like_modifiers_match_only_same_modifier_binding() {
        let super_action = RuntimeAction::PluginCommand {
            plugin_id: "bmux.test".to_string(),
            command_name: "super".to_string(),
            args: vec![],
        };
        let meta_action = RuntimeAction::PluginCommand {
            plugin_id: "bmux.test".to_string(),
            command_name: "meta".to_string(),
            args: vec![],
        };
        let hyper_action = RuntimeAction::PluginCommand {
            plugin_id: "bmux.test".to_string(),
            command_name: "hyper".to_string(),
            args: vec![],
        };
        let modes = BTreeMap::from([(
            "normal".to_string(),
            modal_mode(
                "NORMAL",
                false,
                &[
                    ("super+c", super_action.clone()),
                    ("meta+c", meta_action.clone()),
                    ("hyper+c", hyper_action.clone()),
                ],
            ),
        )]);
        let keymap = Keymap::from_modal_parts_with_scroll(
            Some(250),
            "normal",
            &modes,
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .expect("modal keymap should parse");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('c'), KeyModifiers::SUPER)),
            vec![super_action]
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('c'), KeyModifiers::META)),
            vec![meta_action]
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('c'), KeyModifiers::HYPER)),
            vec![hyper_action]
        );
    }

    #[test]
    fn parse_runtime_action_name_accepts_plugin_command_action() {
        assert_eq!(
            super::parse_runtime_action_name("plugin:bmux.tabs:new-tab")
                .expect("plugin action should parse"),
            RuntimeAction::PluginCommand {
                plugin_id: "bmux.tabs".to_string(),
                command_name: "new-tab".to_string(),
                args: vec![],
            }
        );
    }

    #[test]
    fn modal_keymap_starts_in_configured_mode() {
        let modes = BTreeMap::from([
            (
                "normal".to_string(),
                modal_mode(
                    "NORMAL",
                    false,
                    &[
                        ("i", RuntimeAction::EnterMode("insert".to_string())),
                        ("q", RuntimeAction::Quit),
                    ],
                ),
            ),
            (
                "insert".to_string(),
                modal_mode(
                    "INSERT",
                    true,
                    &[("escape", RuntimeAction::EnterMode("normal".to_string()))],
                ),
            ),
        ]);

        let keymap = Keymap::from_modal_parts_with_scroll(
            Some(250),
            "NoRmAl",
            &modes,
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .expect("modal keymap should parse");
        let processor = new_processor(keymap);
        assert_eq!(processor.active_mode_id(), Some("normal"));
    }

    #[test]
    fn modal_keymap_switches_modes_and_passthrough_behavior() {
        let modes = BTreeMap::from([
            (
                "normal".to_string(),
                modal_mode(
                    "NORMAL",
                    false,
                    &[("i", RuntimeAction::EnterMode("insert".to_string()))],
                ),
            ),
            (
                "insert".to_string(),
                modal_mode(
                    "INSERT",
                    true,
                    &[(
                        "ctrl+a escape",
                        RuntimeAction::EnterMode("normal".to_string()),
                    )],
                ),
            ),
        ]);

        let keymap = Keymap::from_modal_parts_with_scroll(
            Some(250),
            "normal",
            &modes,
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .expect("modal keymap should parse");
        let mut processor = new_processor(keymap);

        assert_eq!(processor.process_chunk(b"x"), Vec::<RuntimeAction>::new());
        assert_eq!(
            processor.process_chunk(b"i"),
            vec![RuntimeAction::EnterMode("insert".to_string())]
        );
        assert_eq!(processor.active_mode_id(), Some("insert"));
        assert_eq!(
            processor.process_chunk(b"x"),
            vec![RuntimeAction::ForwardToPane(vec![b'x'])]
        );
        assert_eq!(
            processor.process_chunk(&[0x1b]),
            vec![RuntimeAction::ForwardToPane(vec![0x1b])]
        );
        assert_eq!(
            processor.process_terminal_event(key_event(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            vec![RuntimeAction::ForwardToPane(vec![0x03])]
        );
        assert_eq!(
            processor.process_chunk(&[0x01]),
            Vec::<RuntimeAction>::new()
        );
        assert_eq!(
            processor.process_chunk(&[0x1b]),
            vec![RuntimeAction::EnterMode("normal".to_string())]
        );
        assert_eq!(processor.active_mode_id(), Some("normal"));
        assert_eq!(processor.process_chunk(b"x"), Vec::<RuntimeAction>::new());
    }

    #[test]
    fn passthrough_mode_prefix_forwards_when_next_key_does_not_complete_chord() {
        let modes = BTreeMap::from([
            ("normal".to_string(), modal_mode("NORMAL", false, &[])),
            (
                "insert".to_string(),
                modal_mode(
                    "INSERT",
                    true,
                    &[(
                        "ctrl+a escape",
                        RuntimeAction::EnterMode("normal".to_string()),
                    )],
                ),
            ),
        ]);

        let keymap = Keymap::from_modal_parts_with_scroll(
            None,
            "insert",
            &modes,
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .expect("modal keymap should parse");
        let mut processor = new_processor(keymap);

        assert_eq!(
            processor.process_chunk(&[0x01]),
            Vec::<RuntimeAction>::new()
        );
        assert_eq!(
            processor.process_chunk(b"x"),
            vec![RuntimeAction::ForwardToPane(vec![0x01, b'x'])]
        );
        assert_eq!(processor.active_mode_id(), Some("insert"));
    }

    /// A passthrough mode with `own` bindings, mode `normal`, and the runtime table `runtime`.
    fn prefix_keymap(
        prefix: &str,
        timeout_ms: Option<u64>,
        own: &[(&str, RuntimeAction)],
        runtime: &[(&str, RuntimeAction)],
    ) -> Keymap {
        let modes = BTreeMap::from([
            (
                "normal".to_string(),
                modal_mode("NORMAL", false, &[("g", RuntimeAction::ScrollTop)]),
            ),
            ("insert".to_string(), modal_mode("INSERT", true, own)),
        ]);
        let none = BTreeMap::new();
        Keymap::from_modal_parts_with_scroll(timeout_ms, "insert", &modes, &none, &none)
            .and_then(|keymap| keymap.with_prefix(prefix, &runtime_bindings(runtime)))
            .expect("valid keymap")
    }

    #[test]
    fn the_prefix_runs_one_command_and_twice_is_sent_once() {
        let keymap = prefix_keymap("ctrl+a", None, &[], &[("d", RuntimeAction::Detach)]);
        let mut processor = new_processor(keymap);
        assert_eq!(processor.process_chunk(b"\x01"), []);
        assert_eq!(processor.process_chunk(b"d"), [RuntimeAction::Detach]);
        assert_eq!(forwarded(processor.process_chunk(b"d")), b"d");
        assert_eq!(forwarded(processor.process_chunk(b"\x01\x01")), b"\x01");
        assert_eq!(forwarded(processor.process_chunk(b"d")), b"d");
        // Not bound after the prefix: the pane gets both, as for every unfinished chord.
        assert_eq!(forwarded(processor.process_chunk(b"\x01x")), b"\x01x");
    }

    /// Held down, the prefix key is pressed once, however often the terminal repeats it.
    #[test]
    fn a_repeat_of_the_prefix_is_no_second_press() {
        let keymap = prefix_keymap("ctrl+a", None, &[], &[("d", RuntimeAction::Detach)]);
        let mut processor = new_processor(keymap);
        let prefix = |kind| {
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('a'),
                KeyModifiers::CONTROL,
                kind,
            ))
        };
        for kind in [
            KeyEventKind::Press,
            KeyEventKind::Repeat,
            KeyEventKind::Repeat,
        ] {
            assert_eq!(processor.process_terminal_event(prefix(kind)), []);
        }
        assert_eq!(processor.process_chunk(b"d"), [RuntimeAction::Detach]);
        assert_eq!(
            processor.process_terminal_event(prefix(KeyEventKind::Press)),
            []
        );
        assert_eq!(
            forwarded(processor.process_terminal_event(prefix(KeyEventKind::Press))),
            b"\x01"
        );
        // The second press held: the pane has the key, and no new chord starts.
        assert_eq!(
            forwarded(processor.process_terminal_event(prefix(KeyEventKind::Repeat))),
            b"\x01"
        );
        assert_eq!(forwarded(processor.process_chunk(b"d")), b"d");

        // Two presses that run a command: their repeats go nowhere.
        let twice = [("ctrl+a", RuntimeAction::ShowHelp)];
        let mut processor = new_processor(prefix_keymap("ctrl+a", None, &[], &twice));
        processor.process_terminal_event(prefix(KeyEventKind::Press));
        assert_eq!(
            processor.process_terminal_event(prefix(KeyEventKind::Press)),
            [RuntimeAction::ShowHelp]
        );
        assert_eq!(
            processor.process_terminal_event(prefix(KeyEventKind::Repeat)),
            []
        );
        assert_eq!(forwarded(processor.process_chunk(b"d")), b"d");
    }

    /// Repeats and releases are asked for only while something tells them from presses.
    #[test]
    fn typing_needs_no_key_events_and_bindings_do() {
        let ctrl_a = |kind| key_with_kind_and(KeyCode::Char('a'), KeyModifiers::CONTROL, kind);
        let letter = |ch, kind| key_with_kind_and(KeyCode::Char(ch), KeyModifiers::NONE, kind);
        let (press, repeat, release) = (
            KeyEventKind::Press,
            KeyEventKind::Repeat,
            KeyEventKind::Release,
        );
        let runtime = [
            ("d", RuntimeAction::Detach),
            ("s", RuntimeAction::EnterScrollMode),
        ];
        let global = [("alt+n", RuntimeAction::ShowHelp)];
        let mut processor = new_processor(prefix_keymap("ctrl+a", None, &global, &runtime));
        let mut needs = |event| {
            processor.process_terminal_event(event);
            processor.needs_key_events()
        };
        // Typing never asks for them, held keys and a terminal that reports all the same
        // included.
        for kind in [press, press, repeat, release] {
            assert!(!needs(letter('x', kind)));
        }
        // The prefix is waited on, held or not, until its command ran and that key is up.
        assert!(needs(ctrl_a(press)));
        assert!(needs(ctrl_a(repeat)));
        assert!(needs(ctrl_a(release)));
        assert!(needs(letter('d', press)));
        assert!(!needs(letter('d', release)));
        // The second prefix goes to the pane, and still must not repeat as a new one.
        assert!(needs(ctrl_a(press)));
        assert!(needs(ctrl_a(press)));
        assert!(needs(ctrl_a(repeat)));
        assert!(!needs(ctrl_a(release)));
        // A binding without a prefix, and one whose release never came.
        let alt_n = |kind| key_with_kind_and(KeyCode::Char('n'), KeyModifiers::ALT, kind);
        assert!(needs(alt_n(press)));
        assert!(!needs(letter('n', release)));
        assert!(needs(alt_n(press)));
        assert!(!needs(letter('x', press)));
        // In scroll mode every key is a command.
        needs(ctrl_a(press));
        assert!(needs(letter('s', press)));
        assert!(needs(letter('s', release)));
    }

    /// Focus left a pane that holds a key: the release is still asked for, so the pane gets it
    /// when the key goes up and not at the next press.
    #[test]
    fn a_key_held_in_a_pane_keeps_key_events_on() {
        let pane = switchy_uuid::Uuid::from_u128(1);
        let mut processor = kitty_processor(0b11);
        processor.retarget(Some(pane));
        let key = |kind| key_with_kind(KeyCode::Char('x'), kind);
        processor.process_terminal_event(key(KeyEventKind::Press));
        assert!(processor.needs_key_events());
        let (left, releases) = processor
            .retarget(Some(switchy_uuid::Uuid::from_u128(2)))
            .unwrap();
        assert_eq!((left, releases.is_empty()), (pane, false));
        processor.set_pane_input_mode(false, false, 0);
        assert_eq!(
            processor.process_terminal_event(key(KeyEventKind::Release)),
            []
        );
        assert!(!processor.needs_key_events());
    }

    /// The terminal changes how it reports keys a round trip after it was asked to. A release
    /// whose press nobody recorded goes nowhere, and one that never comes leaves nothing held.
    #[test]
    fn keys_held_across_a_change_of_key_events_do_not_stick() {
        let key = |kind| key_with_kind(KeyCode::Char('x'), kind);
        let mut processor = kitty_processor(0);
        assert_eq!(
            forwarded(processor.process_terminal_event(key(KeyEventKind::Press))),
            b"x"
        );
        // The pane asks for releases while the key is down.
        processor.set_pane_input_mode(false, false, 0b11);
        assert_eq!(
            processor.process_terminal_event(key(KeyEventKind::Release)),
            []
        );
        processor.process_terminal_event(key(KeyEventKind::Press));
        // It stops asking while the key is down: no release comes.
        processor.set_pane_input_mode(false, false, 0);
        assert!(!processor.needs_key_events());
        // Repeats in the old form are presses to the pane, as they are to a program there.
        assert_eq!(
            forwarded(processor.process_terminal_event(key(KeyEventKind::Press))),
            b"x"
        );
        assert!(processor.held.is_empty() && processor.pending.is_none());
    }

    fn key_with_kind_and(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, modifiers, kind))
    }

    #[test]
    fn an_empty_prefix_is_no_prefix() {
        let keymap = prefix_keymap("", None, &[], &[("d", RuntimeAction::Detach)]);
        let mut processor = new_processor(keymap);
        assert_eq!(forwarded(processor.process_chunk(b"\x01")), b"\x01");
        assert_eq!(forwarded(processor.process_chunk(b"d")), b"d");
    }

    #[test]
    fn a_prefix_waits_as_long_as_the_timeout_says() {
        let detach = [("d", RuntimeAction::Detach)];
        let mut patient = new_processor(prefix_keymap("ctrl+a", None, &[], &detach));
        let mut hasty = new_processor(prefix_keymap("ctrl+a", Some(400), &[], &detach));
        for processor in [&mut patient, &mut hasty] {
            assert_eq!(processor.process_chunk(b"\x01"), []);
        }
        advance_clock(Duration::from_millis(399));
        for processor in [&mut patient, &mut hasty] {
            assert_eq!(processor.process_chunk(b"d"), [RuntimeAction::Detach]);
            assert_eq!(processor.process_chunk(b"\x01"), []);
        }
        advance_clock(Duration::from_millis(400));
        assert_eq!(patient.process_chunk(b"d"), [RuntimeAction::Detach]);
        assert_eq!(forwarded(hasty.process_chunk(b"d")), b"\x01d");
        // Two presses further apart than that are not one prefix pressed twice.
        assert_eq!(hasty.process_chunk(b"\x01"), []);
        advance_clock(Duration::from_millis(400));
        assert_eq!(forwarded(hasty.process_chunk(b"\x01")), b"\x01");
        assert_eq!(hasty.process_chunk(b"d"), [RuntimeAction::Detach]);
    }

    #[test]
    fn a_modes_own_bindings_win_over_the_runtime_table() {
        let own = [
            ("ctrl+a d", RuntimeAction::Quit),
            ("ctrl+a g x", RuntimeAction::ShowHelp),
        ];
        let runtime = [
            ("d", RuntimeAction::Detach),
            ("g", RuntimeAction::ScrollBottom),
            ("z", RuntimeAction::EnterMode("normal".to_string())),
            ("y", RuntimeAction::CopyScrollback),
        ];
        let mut processor = new_processor(prefix_keymap("ctrl+a", None, &own, &runtime));
        assert_eq!(processor.process_chunk(b"\x01d"), [RuntimeAction::Quit]);
        assert_eq!(
            processor.process_chunk(b"\x01gx"),
            [RuntimeAction::ShowHelp]
        );
        // Mode `normal` has the table without the prefix, below its own bindings.
        processor.process_chunk(b"\x01z");
        assert_eq!(processor.active_mode_id(), Some("normal"));
        assert_eq!(processor.process_chunk(b"g"), [RuntimeAction::ScrollTop]);
        assert_eq!(
            processor.process_chunk(b"y"),
            [RuntimeAction::CopyScrollback]
        );

        // The prefix key itself bound in the mode: that binding runs at once.
        let own = [("ctrl+a", RuntimeAction::ShowHelp)];
        let mut processor = new_processor(prefix_keymap("ctrl+a", None, &own, &runtime));
        assert_eq!(processor.process_chunk(b"\x01"), [RuntimeAction::ShowHelp]);
        assert_eq!(forwarded(processor.process_chunk(b"d")), b"d");
    }

    #[test]
    fn the_doctor_lists_modes_a_key_can_enter() {
        let runtime = [("d", RuntimeAction::Detach)];
        let report = prefix_keymap("ctrl+a", None, &[], &runtime).doctor_report();
        assert_eq!(report.runtime.len(), 1);
        assert_eq!(report.runtime[0].chord, "ctrl+a d");
        assert!(report.modes.is_empty(), "{:?}", report.modes);

        let own = [("ctrl+n", RuntimeAction::EnterMode("normal".to_string()))];
        let report = prefix_keymap("", None, &own, &runtime).doctor_report();
        assert!(report.runtime.is_empty());
        let normal: Vec<_> = report.modes["normal"].iter().map(|b| &b.chord).collect();
        assert_eq!(normal, ["g", "d"]);
    }

    fn key_with_kind(code: KeyCode, kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind,
            state: KeyEventState::NONE,
            alternates: bmux_terminal::event::KeyAlternates::default(),
        })
    }

    fn forwarded(actions: Vec<RuntimeAction>) -> Vec<u8> {
        actions
            .into_iter()
            .flat_map(|action| match action {
                RuntimeAction::ForwardToPane(bytes) | RuntimeAction::ForwardUntyped(bytes) => bytes,
                other => panic!("unexpected action {other:?}"),
            })
            .collect()
    }

    fn kitty_processor(flags: u8) -> InputProcessor {
        let keymap = Keymap::from_parts("ctrl+a", Some(50), &BTreeMap::new(), &BTreeMap::new())
            .expect("valid keymap");
        let mut processor = new_processor(keymap);
        processor.set_pane_input_mode(false, false, flags);
        processor
    }

    /// A pane that asked for releases gets one press and one release of a doubled prefix.
    #[test]
    fn a_doubled_prefix_is_one_press_and_one_release() {
        let keymap = prefix_keymap("ctrl+a", None, &[], &[("d", RuntimeAction::Detach)]);
        let flags = bmux_keyboard::encode::flags::DISAMBIGUATE_ESCAPE_CODES
            | bmux_keyboard::encode::flags::REPORT_EVENT_TYPES;
        let key = |kind| {
            let mut event = key_event(KeyCode::Char('a'), KeyModifiers::CONTROL);
            if let Event::Key(key) = &mut event {
                key.kind = kind;
            }
            event
        };
        let sent = |kinds: &[KeyEventKind]| {
            let mut processor = InputProcessor::new(keymap.clone(), true).with_clock(manual_now);
            processor.set_pane_input_mode(false, false, flags);
            let sent: Vec<_> = kinds
                .iter()
                .flat_map(|kind| forwarded(processor.process_terminal_event(key(*kind))))
                .collect();
            String::from_utf8(sent).unwrap()
        };
        let (press, release) = (KeyEventKind::Press, KeyEventKind::Release);
        assert_eq!(sent(&[press, release]), "");
        assert_eq!(
            sent(&[press, release, press, release]),
            "\x1b[97;5u\x1b[97;5:3u"
        );
    }

    /// Keypad keys type their characters, in application keypad mode (`DECKPAM`) too, or send
    /// their own key numbers to a kitty-protocol pane; media keys and modifiers alone reach only
    /// panes that asked for them.
    #[test]
    fn keypad_media_and_lone_modifier_keys_encode_for_the_panes_mode() {
        use bmux_terminal::event::{MediaKeyCode, ModifierKeyCode};
        let keypad = |code| {
            Event::Key(KeyEvent {
                code,
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Press,
                state: KeyEventState::KEYPAD,
                alternates: bmux_terminal::event::KeyAlternates::default(),
            })
        };
        let mut processor = kitty_processor(0);
        assert_eq!(
            forwarded(processor.process_terminal_event(keypad(KeyCode::Char('1')))),
            b"1"
        );
        processor.set_pane_input_mode(false, true, 0);
        assert_eq!(
            forwarded(processor.process_terminal_event(keypad(KeyCode::Char('1')))),
            b"1"
        );
        assert_eq!(
            forwarded(processor.process_terminal_event(keypad(KeyCode::Enter))),
            b"\r"
        );
        let media = || key_event(KeyCode::Media(MediaKeyCode::PlayPause), KeyModifiers::NONE);
        let shift = || {
            key_event(
                KeyCode::Modifier(ModifierKeyCode::LeftShift),
                KeyModifiers::SHIFT,
            )
        };
        assert_eq!(forwarded(processor.process_terminal_event(media())), b"");
        assert_eq!(forwarded(processor.process_terminal_event(shift())), b"");
        let mut kitty = kitty_processor(0b1001);
        assert_eq!(
            forwarded(kitty.process_terminal_event(keypad(KeyCode::Char('1')))),
            b"\x1b[57400u"
        );
        assert_eq!(
            forwarded(kitty.process_terminal_event(media())),
            b"\x1b[57430u"
        );
        assert_eq!(
            forwarded(kitty.process_terminal_event(shift())),
            b"\x1b[57441;2u"
        );
    }

    /// Held keys reach a pane that pushed `CSI > 3 u` as kitty sends them: W press, D press,
    /// D release, W release, each in order, repeats as text.
    #[test]
    fn a_pane_that_asked_for_event_types_gets_presses_repeats_and_releases_in_order() {
        let mut processor = kitty_processor(0b11);
        let mut sent = Vec::new();
        for (code, kind) in [
            (KeyCode::Char('w'), KeyEventKind::Press),
            (KeyCode::Char('d'), KeyEventKind::Press),
            (KeyCode::Char('d'), KeyEventKind::Repeat),
            (KeyCode::Char('d'), KeyEventKind::Release),
            (KeyCode::Char('w'), KeyEventKind::Release),
        ] {
            sent.push(forwarded(
                processor.process_terminal_event(key_with_kind(code, kind)),
            ));
        }
        assert_eq!(
            sent,
            [
                b"w".to_vec(),
                b"d".to_vec(),
                b"d".to_vec(),
                b"\x1b[100;1:3u".to_vec(),
                b"\x1b[119;1:3u".to_vec(),
            ]
        );
    }

    /// A pane that never pushed flags gets exactly the legacy bytes, and no releases.
    #[test]
    fn a_pane_without_flags_gets_legacy_bytes_and_no_releases() {
        let mut processor = kitty_processor(0);
        let mut sent = Vec::new();
        for (code, kind) in [
            (KeyCode::Char('w'), KeyEventKind::Press),
            (KeyCode::Char('w'), KeyEventKind::Repeat),
            (KeyCode::Char('w'), KeyEventKind::Release),
            (KeyCode::Esc, KeyEventKind::Press),
            (KeyCode::Esc, KeyEventKind::Release),
            (KeyCode::Up, KeyEventKind::Press),
        ] {
            sent.extend(forwarded(
                processor.process_terminal_event(key_with_kind(code, kind)),
            ));
        }
        assert_eq!(sent, b"ww\x1b\x1b[A");
    }

    /// The prefix key's press goes to bmux's bindings, so its release never reaches the pane
    /// (no orphan release), while the chord's keys forwarded to the pane are released there.
    #[test]
    fn releases_of_keys_bindings_consumed_do_not_reach_the_pane() {
        let runtime = runtime_bindings(&[("o", focus_action("next"))]);
        let keymap =
            Keymap::from_parts("ctrl+a", Some(50), &runtime, &BTreeMap::new()).expect("keymap");
        let mut processor = new_processor(keymap);
        processor.set_pane_input_mode(false, false, 0b11);
        let ctrl_a = |kind| {
            Event::Key(KeyEvent {
                code: KeyCode::Char('a'),
                modifiers: KeyModifiers::CONTROL,
                kind,
                state: KeyEventState::NONE,
                alternates: bmux_terminal::event::KeyAlternates::default(),
            })
        };
        assert_eq!(
            processor.process_terminal_event(ctrl_a(KeyEventKind::Press)),
            Vec::<RuntimeAction>::new()
        );
        // The prefix waits for its chord: its release is held back with it.
        assert_eq!(
            processor.process_terminal_event(ctrl_a(KeyEventKind::Release)),
            Vec::<RuntimeAction>::new()
        );
        assert_eq!(
            processor
                .process_terminal_event(key_with_kind(KeyCode::Char('o'), KeyEventKind::Press)),
            vec![focus_action("next")]
        );
        // The binding took both presses: neither release reaches the pane.
        assert_eq!(
            processor
                .process_terminal_event(key_with_kind(KeyCode::Char('o'), KeyEventKind::Release)),
            Vec::<RuntimeAction>::new()
        );
        // A key released that was pressed before bmux saw it is dropped too.
        assert_eq!(
            processor
                .process_terminal_event(key_with_kind(KeyCode::Char('x'), KeyEventKind::Release)),
            Vec::<RuntimeAction>::new()
        );
    }

    /// A prefix that turns out to be typed (no binding follows) reaches the pane with its
    /// release, after its press.
    #[test]
    fn a_release_held_back_with_a_pending_chord_follows_its_press() {
        let runtime = runtime_bindings(&[("o", focus_action("next"))]);
        let keymap =
            Keymap::from_parts("ctrl+a", Some(50), &runtime, &BTreeMap::new()).expect("keymap");
        let mut processor = new_processor(keymap);
        processor.set_pane_input_mode(false, false, 0b11);
        let ctrl_a = |kind| {
            Event::Key(KeyEvent {
                code: KeyCode::Char('a'),
                modifiers: KeyModifiers::CONTROL,
                kind,
                state: KeyEventState::NONE,
                alternates: bmux_terminal::event::KeyAlternates::default(),
            })
        };
        let _ = processor.process_terminal_event(ctrl_a(KeyEventKind::Press));
        let _ = processor.process_terminal_event(ctrl_a(KeyEventKind::Release));
        assert_eq!(
            forwarded(
                processor
                    .process_terminal_event(key_with_kind(KeyCode::Char('z'), KeyEventKind::Press))
            ),
            b"\x1b[97;5u\x1b[97;5:3uz"
        );
    }

    /// Focus moving to another pane releases the keys still held in the first, encoded as it
    /// asked; the second pane gets no releases for presses it never saw.
    #[test]
    fn retargeting_releases_held_keys_in_the_previous_pane() {
        let first = switchy_uuid::Uuid::from_u128(1);
        let second = switchy_uuid::Uuid::from_u128(2);
        let mut processor = kitty_processor(0b11);
        assert_eq!(processor.retarget(Some(first)), None);
        let _ = processor
            .process_terminal_event(key_with_kind(KeyCode::Char('w'), KeyEventKind::Press));
        let _ = processor.process_terminal_event(key_with_kind(KeyCode::Up, KeyEventKind::Press));
        assert_eq!(processor.retarget(Some(first)), None);
        let (pane, releases) = processor
            .retarget(Some(second))
            .expect("held keys released");
        assert_eq!(pane, first);
        assert_eq!(releases, b"\x1b[119;1:3u\x1b[1;1:3A");
        assert_eq!(
            processor
                .process_terminal_event(key_with_kind(KeyCode::Char('w'), KeyEventKind::Release)),
            Vec::<RuntimeAction>::new()
        );
    }

    /// Modifiers held alone, and keypad keys, are released in the pane that got their press, as
    /// the keys they are.
    #[test]
    fn retargeting_releases_modifiers_and_keypad_keys() {
        use bmux_terminal::event::ModifierKeyCode;
        let first = switchy_uuid::Uuid::from_u128(1);
        let second = switchy_uuid::Uuid::from_u128(2);
        let mut processor = kitty_processor(0b1011);
        assert_eq!(processor.retarget(Some(first)), None);
        let control = KeyCode::Modifier(ModifierKeyCode::LeftControl);
        assert_eq!(
            forwarded(
                processor.process_terminal_event(key_with_kind(control, KeyEventKind::Press))
            ),
            b"\x1b[57442u"
        );
        let mut one = KeyEvent::from(KeyCode::Char('1'));
        one.state = KeyEventState::KEYPAD;
        let _ = processor.process_terminal_event(Event::Key(one));
        let (pane, releases) = processor.retarget(Some(second)).expect("releases");
        assert_eq!(pane, first);
        assert_eq!(
            String::from_utf8(releases).unwrap(),
            "\x1b[57400;1:3u\x1b[57442;1:3u"
        );
        assert_eq!(
            processor.process_terminal_event(key_with_kind(control, KeyEventKind::Release)),
            Vec::<RuntimeAction>::new(),
            "the second pane never got the press"
        );
    }

    /// A binding on Ctrl+4 to Ctrl+7 and the like never fires in a terminal that sends the same
    /// byte for another key; the doctor says which key that is.
    #[test]
    fn the_doctor_names_bindings_that_need_the_kitty_protocol() {
        let global = global_bindings(&[
            ("ctrl+4", RuntimeAction::ShowHelp),
            ("ctrl+7", RuntimeAction::ShowHelp),
            ("ctrl+]", RuntimeAction::ShowHelp),
            ("ctrl+_", RuntimeAction::ShowHelp),
            ("ctrl+k", RuntimeAction::ShowHelp),
            ("alt+4", RuntimeAction::ShowHelp),
        ]);
        let keymap = Keymap::from_parts("ctrl+a", None, &BTreeMap::new(), &global).unwrap();
        assert_eq!(
            keymap.doctor_report().kitty_only,
            [
                r"global 'ctrl+4': other terminals send 'ctrl+\' for 'ctrl+4'",
                "global 'ctrl+7': other terminals send 'ctrl+_' for 'ctrl+7'",
            ]
        );
        let modes = BTreeMap::from([(
            "normal".to_string(),
            modal_mode("Normal", false, &[("ctrl+5", RuntimeAction::ShowHelp)]),
        )]);
        let none = BTreeMap::new();
        let modal =
            Keymap::from_modal_parts_with_scroll(None, "normal", &modes, &none, &none).unwrap();
        assert_eq!(
            modal.doctor_report().kitty_only,
            ["mode normal 'ctrl+5': other terminals send 'ctrl+]' for 'ctrl+5'"]
        );
        assert_eq!(
            Keymap::default_runtime().doctor_report().kitty_only,
            [""; 0]
        );
    }
}
