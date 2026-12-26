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
use std::time::{Duration, Instant};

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
    bindings: Vec<KeyBinding>,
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
    pub scroll: Vec<DoctorBinding>,
    pub overlaps: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DecodedStroke {
    kind: bmux_terminal::event::KeyEventKind,
    stroke: KeyStroke,
    /// What the key types without modifiers, where the host reports it.
    unshifted: Option<char>,
    raw: Vec<u8>,
    /// What the key's release sends to a pane that asked for releases, where only the event
    /// knows it (a keypad key, a key with alternates).
    release: Option<Vec<u8>>,
}

impl DecodedStroke {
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
            "plugin:bmux.sessions:new-session".to_string(),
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

        KeymapDoctorReport {
            global,
            runtime,
            scroll,
            overlaps: self.overlap_warnings(),
        }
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
        ("page_up", RuntimeAction::ScrollUpPage),
        ("page_down", RuntimeAction::ScrollDownPage),
        ("g", RuntimeAction::ScrollTop),
        ("shift+g", RuntimeAction::ScrollBottom),
        ("v", RuntimeAction::BeginSelection),
        ("y", RuntimeAction::CopyScrollback),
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
            active_mode,
            enhanced,
            key_encoding_modes: KeyEncodingModes::default(),
            keyboard_flags: 0,
            held: Vec::new(),
            held_alone: BTreeMap::new(),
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

        let Some(input_event) = terminal_event_to_input_event(
            &event,
            self.enhanced,
            self.key_encoding_modes,
            self.keyboard_flags,
        ) else {
            return actions;
        };
        if let InputEvent::RawBytes(_) = &input_event
            && let Event::Key(key) = &event
            && self.keyboard_flags & bmux_keyboard::encode::flags::REPORT_EVENT_TYPES != 0
        {
            // A key that makes no stroke. As for others, a pane gets the release of a press it
            // got, wherever input goes by then.
            if key.kind == bmux_terminal::event::KeyEventKind::Release {
                if self.held_alone.remove(&key.code).is_none() {
                    return actions;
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
        if let InputEvent::Key(decoded) = &input_event
            && decoded.kind == bmux_terminal::event::KeyEventKind::Release
        {
            self.process_release(decoded.clone(), &mut actions);
            return actions;
        }
        actions.extend(self.process_input_events(std::iter::once(input_event)));
        actions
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
        if self.let_go(key) && !decoded.raw.is_empty() {
            actions.push(RuntimeAction::ForwardToPane(decoded.raw));
        }
    }

    /// Forget that the key `names` names is held in the pane; whether it was. A key that
    /// repeated after Shift changed is held under both characters, and let go of under both.
    fn let_go(&mut self, names: KeyNames) -> bool {
        let held = self.held.len();
        self.held.retain(|key| !key.names.same_key(names));
        self.held.len() < held
    }

    /// Forward a resolved chord's keys to the pane, with the releases that arrived while it was
    /// pending, and remember which keys stay held there.
    fn forward_pending(&mut self, pending: PendingChord, actions: &mut Vec<RuntimeAction>) {
        let reports_releases =
            self.keyboard_flags & bmux_keyboard::encode::flags::REPORT_EVENT_TYPES != 0;
        let mut bytes = Vec::new();
        let mut released = pending.released.into_iter().peekable();
        for (index, decoded) in pending.decoded.into_iter().enumerate() {
            bytes.extend_from_slice(&decoded.raw);
            // A press that sent nothing is owed no release.
            if reports_releases && !decoded.raw.is_empty() {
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

        self.sync_scroll_mode(&actions);
        actions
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
            let strokes: Vec<KeyStroke> = pending.decoded.iter().map(|item| item.stroke).collect();

            if self.scroll_mode {
                let exact_scroll = self.keymap.exact_scroll_action(&strokes);
                let longer_scroll = self.keymap.has_longer_scroll_match(&strokes);
                let any_scroll_prefix = self.keymap.has_any_scroll_prefix(&strokes);
                if let Some(action) = exact_scroll {
                    if longer_scroll && !force_timeout {
                        break;
                    }
                    actions.push(action);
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
                actions.push(action);
                self.pending = None;
                continue;
            }

            if any_prefix && !force_timeout {
                break;
            }

            let pending_len = strokes.len();
            if let Some((matched_len, action)) =
                self.best_exact_prefix_len(active_mode, pending_len.saturating_sub(1))
            {
                let remainder = self.consume_prefix(matched_len);
                actions.push(action);
                if remainder.is_empty() {
                    self.pending = None;
                    continue;
                }
                // Releases of the keys the binding took are dropped; the rest stay with the
                // keys still pending, counted from them.
                let released = self.pending.take().map_or_default(|pending| {
                    pending
                        .released
                        .into_iter()
                        .filter(|(after, _)| *after > matched_len)
                        .map(|(after, release)| (after - matched_len, release))
                        .collect()
                });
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
        for len in (1..=max_len).rev() {
            let strokes: Vec<KeyStroke> = pending
                .decoded
                .iter()
                .take(len)
                .map(|item| item.stroke)
                .collect();
            let action = active_mode.map_or_else(
                || self.keymap.exact_action(&strokes),
                |mode_id| self.keymap.exact_action_for_mode(mode_id, &strokes),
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

    fn sync_scroll_mode(&mut self, actions: &[RuntimeAction]) {
        for action in actions {
            match action {
                RuntimeAction::EnterScrollMode => self.scroll_mode = true,
                RuntimeAction::ExitScrollMode => self.scroll_mode = false,
                RuntimeAction::EnterMode(mode_id) => {
                    self.active_mode = Some(canonical_mode_id(mode_id));
                }
                _ => {}
            }
        }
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
    use std::time::{Duration, Instant};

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
                plugin_id: "bmux.sessions".to_string(),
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
                    plugin_id: "bmux.sessions".to_string(),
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
                plugin_id: "bmux.sessions".to_string(),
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
                RuntimeAction::ForwardToPane(bytes) => bytes,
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

    /// Keypad keys type their characters, or `SS3` sequences in application keypad mode
    /// (`DECKPAM`), or their own key numbers for a kitty-protocol pane; media keys and modifiers
    /// alone reach only panes that asked for them.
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
            b"\x1bOq"
        );
        assert_eq!(
            forwarded(processor.process_terminal_event(keypad(KeyCode::Enter))),
            b"\x1bOM"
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

    /// A binding on a function key fires, whether or not the pane has an encoding for the key
    /// (F13 has no legacy one); unbound, the key goes to the pane or nowhere.
    #[test]
    fn plain_function_keys_can_be_bound() {
        let global = global_bindings(&[
            ("f5", RuntimeAction::ShowHelp),
            ("f13", RuntimeAction::Detach),
        ]);
        let keymap = Keymap::from_parts("ctrl+a", Some(50), &BTreeMap::new(), &global)
            .expect("valid keymap");
        let mut processor = new_processor(keymap);
        let mut press = |n| {
            let actions =
                processor.process_terminal_event(key_event(KeyCode::F(n), KeyModifiers::NONE));
            let release = key_with_kind(KeyCode::F(n), KeyEventKind::Release);
            assert_eq!(processor.process_terminal_event(release), []);
            actions
        };
        assert_eq!(press(5), [RuntimeAction::ShowHelp]);
        assert_eq!(press(13), [RuntimeAction::Detach]);
        assert_eq!(
            press(6),
            [RuntimeAction::ForwardToPane(b"\x1b[17~".to_vec())]
        );
        assert_eq!(press(14), []);
    }

    /// What a pane that pushed `flags` gets of `sent`, one entry per host sequence, and the
    /// processor after it.
    #[cfg(unix)]
    fn from_kitty_host(flags: u8, sent: &[&str]) -> (InputProcessor, Vec<String>) {
        let mut processor = kitty_processor(flags);
        processor.retarget(Some(switchy_uuid::Uuid::from_u128(1)));
        let got = sent
            .iter()
            .map(|bytes| {
                let actions = bmux_terminal::event::decode_input(bytes.as_bytes())
                    .into_iter()
                    .flat_map(|event| processor.process_terminal_event(event))
                    .collect();
                String::from_utf8(forwarded(actions)).unwrap()
            })
            .collect();
        (processor, got)
    }

    /// Shift pressed or let go of while a key is held changes the character its release types;
    /// the pane still gets that release, once, and nothing more when focus moves on.
    #[cfg(unix)]
    #[test]
    fn a_release_finds_its_press_when_shift_changed_between() {
        for (sent, expected) in [
            // `2` pressed, then Shift, then `2` let go.
            (&["2", "\x1b[50:64;2:3u"][..], &["2", "\x1b[50;2:3u"][..]),
            // The same, held until it repeats with Shift.
            (&["2", "@", "\x1b[50:64;2:3u"], &["2", "@", "\x1b[50;2:3u"]),
            // Ctrl+Shift+`-`, Shift let go first.
            (
                &["\x1b[45:95;6u", "\x1b[45;5:3u"],
                &["\x1b[45;6u", "\x1b[45;5:3u"],
            ),
            // A letter outside ASCII, with Shift let go first and with Shift pressed.
            (&["É", "\x1b[233;1:3u"], &["É", "\x1b[233;1:3u"]),
            (&["é", "\x1b[233:201;2:3u"], &["é", "\x1b[233;2:3u"]),
        ] {
            let (mut processor, got) = from_kitty_host(0b11, sent);
            assert_eq!(got, expected, "{sent:?}");
            let next = Some(switchy_uuid::Uuid::from_u128(2));
            assert_eq!(processor.retarget(next), None, "{sent:?} is still held");
        }
    }

    /// Another key's release is not taken for the held key's.
    #[cfg(unix)]
    #[test]
    fn a_release_with_shift_leaves_other_keys_held() {
        let (mut processor, got) = from_kitty_host(0b11, &["2", "\x1b[51:35;2:3u"]);
        assert_eq!(got, ["2", ""]);
        let next = Some(switchy_uuid::Uuid::from_u128(2));
        let (_, releases) = processor.retarget(next).expect("2 is held");
        assert_eq!(releases, b"\x1b[50;1:3u");
    }

    /// A release that arrives while a chord waits finds its press there by either name too: it
    /// follows the press to the pane, or goes nowhere when a binding took the press.
    #[cfg(unix)]
    #[test]
    fn a_release_in_a_pending_chord_finds_its_press_when_shift_changed_between() {
        // The chord `2 x` holds the press back while Shift goes down and `2` is let go.
        let runtime = runtime_bindings(&[]);
        let global = global_bindings(&[("2 x", RuntimeAction::ShowHelp)]);
        let mut processor = new_processor(
            Keymap::from_parts("ctrl+a", Some(50), &runtime, &global).expect("valid keymap"),
        );
        processor.set_pane_input_mode(false, false, 0b11);
        let mut send = |bytes: &str| {
            bmux_terminal::event::decode_input(bytes.as_bytes())
                .into_iter()
                .flat_map(|event| processor.process_terminal_event(event))
                .collect::<Vec<_>>()
        };
        assert_eq!(send("2"), []);
        assert_eq!(send("\x1b[50:64;2:3u"), []);
        assert_eq!(forwarded(send("Y")), b"2\x1b[50;2:3uY");
        assert_eq!(send("2"), []);
        assert_eq!(send("\x1b[50:64;2:3u"), []);
        assert_eq!(send("x"), [RuntimeAction::ShowHelp]);
    }

    /// F13 has no legacy bytes, so a program that asked only for event types (`CSI > 2 u`) sees
    /// neither its press nor a release it could not match to one.
    #[test]
    fn a_press_without_bytes_has_no_release() {
        let mut processor = kitty_processor(0b10);
        for kind in [KeyEventKind::Press, KeyEventKind::Release] {
            let event = key_with_kind(KeyCode::F(13), kind);
            assert_eq!(processor.process_terminal_event(event), []);
        }
    }

    /// One key: what a legacy host sends for it, what a kitty host sends (with the flags bmux
    /// pushes there), and what a program gets without kitty flags and with `CSI > 1 u`.
    #[cfg(all(unix, feature = "kitty-keyboard"))]
    struct HostKey {
        name: &'static str,
        legacy_host: &'static str,
        kitty_host: &'static str,
        legacy_program: &'static str,
        kitty_program: &'static str,
    }

    #[cfg(all(unix, feature = "kitty-keyboard"))]
    const fn host_key(
        name: &'static str,
        legacy_host: &'static str,
        kitty_host: &'static str,
        legacy_program: &'static str,
        kitty_program: &'static str,
    ) -> HostKey {
        HostKey {
            name,
            legacy_host,
            kitty_host,
            legacy_program,
            kitty_program,
        }
    }

    #[cfg(all(unix, feature = "kitty-keyboard"))]
    #[rustfmt::skip]
    const HOST_KEYS: &[HostKey] = &[
        host_key("f1", "\x1bOP", "\x1b[P", "\x1bOP", "\x1bOP"),
        host_key("f3", "\x1bOR", "\x1b[13~", "\x1bOR", "\x1bOR"),
        host_key("f4", "\x1bOS", "\x1b[S", "\x1bOS", "\x1bOS"),
        host_key("f5", "\x1b[15~", "\x1b[15~", "\x1b[15~", "\x1b[15~"),
        host_key("f6", "\x1b[17~", "\x1b[17~", "\x1b[17~", "\x1b[17~"),
        host_key("f7", "\x1b[18~", "\x1b[18~", "\x1b[18~", "\x1b[18~"),
        host_key("f8", "\x1b[19~", "\x1b[19~", "\x1b[19~", "\x1b[19~"),
        host_key("f9", "\x1b[20~", "\x1b[20~", "\x1b[20~", "\x1b[20~"),
        host_key("f10", "\x1b[21~", "\x1b[21~", "\x1b[21~", "\x1b[21~"),
        host_key("f11", "\x1b[23~", "\x1b[23~", "\x1b[23~", "\x1b[23~"),
        host_key("f12", "\x1b[24~", "\x1b[24~", "\x1b[24~", "\x1b[24~"),
        host_key("shift+f3", "\x1b[1;2R", "\x1b[13;2~", "\x1b[1;2R", "\x1b[13;2~"),
        host_key("ctrl+f3", "\x1b[1;5R", "\x1b[13;5~", "\x1b[1;5R", "\x1b[13;5~"),
        host_key("shift+f1", "\x1b[1;2P", "\x1b[1;2P", "\x1b[1;2P", "\x1b[1;2P"),
        host_key("shift+f5", "\x1b[15;2~", "\x1b[15;2~", "\x1b[15;2~", "\x1b[15;2~"),
        host_key("ctrl+f12", "\x1b[24;5~", "\x1b[24;5~", "\x1b[24;5~", "\x1b[24;5~"),
        host_key("left", "\x1b[D", "\x1b[D", "\x1b[D", "\x1b[D"),
        host_key("ctrl+left", "\x1b[1;5D", "\x1b[1;5D", "\x1b[1;5D", "\x1b[1;5D"),
        host_key("alt+up", "\x1b[1;3A", "\x1b[1;3A", "\x1b[1;3A", "\x1b[1;3A"),
        host_key("shift+home", "\x1b[1;2H", "\x1b[1;2H", "\x1b[1;2H", "\x1b[1;2H"),
        host_key("ctrl+end", "\x1b[1;5F", "\x1b[1;5F", "\x1b[1;5F", "\x1b[1;5F"),
        host_key("ctrl+pgup", "\x1b[5;5~", "\x1b[5;5~", "\x1b[5;5~", "\x1b[5;5~"),
        host_key("shift+del", "\x1b[3;2~", "\x1b[3;2~", "\x1b[3;2~", "\x1b[3;2~"),
        host_key("ctrl+c", "\x03", "\x1b[99;5u", "\x03", "\x1b[99;5u"),
        host_key("ctrl+space", "\0", "\x1b[32;5u", "\0", "\x1b[32;5u"),
        host_key("ctrl+\\", "\x1c", "\x1b[92;5u", "\x1c", "\x1b[92;5u"),
        host_key("ctrl+]", "\x1d", "\x1b[93;5u", "\x1d", "\x1b[93;5u"),
        host_key("ctrl+alt+]", "\x1b\x1d", "\x1b[93;7u", "\x1b\x1d", "\x1b[93;7u"),
        host_key("backspace", "\x7f", "\x7f", "\x7f", "\x7f"),
    ];

    /// Keys only a kitty host tells apart from others, which a legacy host sends the bytes of:
    /// name, host, legacy program, kitty program.
    #[cfg(all(unix, feature = "kitty-keyboard"))]
    #[rustfmt::skip]
    const KITTY_HOST_KEYS: &[(&str, &str, &str, &str)] = &[
        // Ctrl+Space, Ctrl+^ and Ctrl+_ typed with Shift on a US keyboard.
        ("ctrl+@", "\x1b[50:64;6u", "\0", "\x1b[50;6u"),
        ("ctrl+^", "\x1b[54:94;6u", "\x1e", "\x1b[54;6u"),
        ("ctrl+_", "\x1b[45:95;6u", "\x1f", "\x1b[45;6u"),
        // The same bytes for the shifted keys beside the letters.
        ("ctrl+`", "\x1b[96;5u", "\0", "\x1b[96;5u"),
        ("ctrl+~", "\x1b[96:126;6u", "\x1e", "\x1b[96;6u"),
        ("ctrl+{", "\x1b[91:123;6u", "\x1b", "\x1b[91;6u"),
        ("ctrl+|", "\x1b[92:124;6u", "\x1c", "\x1b[92;6u"),
        ("ctrl+}", "\x1b[93:125;6u", "\x1d", "\x1b[93;6u"),
        // The digit aliases.
        ("ctrl+2", "\x1b[50;5u", "\0", "\x1b[50;5u"),
        ("ctrl+3", "\x1b[51;5u", "\x1b", "\x1b[51;5u"),
        ("ctrl+4", "\x1b[52;5u", "\x1c", "\x1b[52;5u"),
        ("ctrl+5", "\x1b[53;5u", "\x1d", "\x1b[53;5u"),
        ("ctrl+6", "\x1b[54;5u", "\x1e", "\x1b[54;5u"),
        ("ctrl+7", "\x1b[55;5u", "\x1f", "\x1b[55;5u"),
        ("ctrl+8", "\x1b[56;5u", "\x7f", "\x1b[56;5u"),
        // Escape and Backspace.
        ("ctrl+[", "\x1b[91;5u", "\x1b", "\x1b[91;5u"),
        ("shift+backspace", "\x1b[127;2u", "\x7f", "\x1b[127;2u"),
    ];

    /// A legacy host's Ctrl+^ and Ctrl+_, which do not say which keys typed them.
    #[cfg(all(unix, feature = "kitty-keyboard"))]
    const LEGACY_HOST_KEYS: &[(&str, &str, &str, &str)] = &[
        ("ctrl+^", "\x1e", "\x1e", "\x1b[94;5u"),
        ("ctrl+_", "\x1f", "\x1f", "\x1b[95;5u"),
    ];

    /// From the bytes a host terminal sends, through its decoder and the input processor, to
    /// the bytes the pane's program reads.
    #[cfg(all(unix, feature = "kitty-keyboard"))]
    #[test]
    fn host_bytes_reach_the_program_in_the_encoding_it_expects() {
        let pane_bytes = |sent: &str, kitty_host: bool, keyboard_flags: u8| {
            let keymap = Keymap::from_parts("ctrl+a", Some(50), &BTreeMap::new(), &BTreeMap::new())
                .expect("valid keymap");
            let mut processor = InputProcessor::new(keymap, kitty_host).with_clock(manual_now);
            processor.set_pane_input_mode(false, false, keyboard_flags);
            let actions = bmux_terminal::event::decode_input(sent.as_bytes())
                .into_iter()
                .flat_map(|event| processor.process_terminal_event(event))
                .collect();
            String::from_utf8(forwarded(actions)).unwrap()
        };
        let legacy = HOST_KEYS
            .iter()
            .map(|key| {
                let HostKey {
                    name,
                    legacy_host,
                    legacy_program,
                    kitty_program,
                    ..
                } = *key;
                (name, legacy_host, legacy_program, kitty_program)
            })
            .chain(LEGACY_HOST_KEYS.iter().copied())
            .map(|key| (false, key));
        let kitty = HOST_KEYS
            .iter()
            .map(|key| {
                let HostKey {
                    name,
                    kitty_host,
                    legacy_program,
                    kitty_program,
                    ..
                } = *key;
                (name, kitty_host, legacy_program, kitty_program)
            })
            .chain(KITTY_HOST_KEYS.iter().copied())
            .map(|key| (true, key));
        for (kitty_host, (name, sent, legacy_program, kitty_program)) in legacy.chain(kitty) {
            for (keyboard_flags, expected) in [(0, legacy_program), (1, kitty_program)] {
                assert_eq!(
                    pane_bytes(sent, kitty_host, keyboard_flags),
                    expected,
                    "{name} from a host with kitty keys {kitty_host} to a program with flags \
                     {keyboard_flags}"
                );
            }
        }
    }
}
