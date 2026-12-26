//! Convert a recording into a playbook that types what was typed.
//!
//! A recording holds, for each session, the layouts it had (the pane runtime's
//! `pane-runtime-recorded-events-v1`: one when the recording starts and one for
//! each change), the bytes typed into each pane, and each pane's output. The
//! playbook makes the same panes, types the same bytes, and checks the output.
//!
//! - **Layout**: the playbook's own panes are followed in a [`LayoutTree`], so a
//!   pane is always named by the index it has when the playbook runs.
//! - **Timing**: before each step the playbook waits for what the screens showed
//!   at that moment ([`Converter::barrier`]). It only sleeps when the output has
//!   nothing to wait for.
//! - **Checks**: lines the output added become `assert-screen` steps.
//!
//! Sessions are independent of each other, and a playbook cannot go back to a
//! session it left. So they follow one another, each complete.

mod layout;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use bmux_pane_runtime_plugin_api::pane_runtime_recorded_events_v1::{
    RecordedEvent, RecordedLayout, RecordedNode, RecordedPane, RecordedSize,
};
use bmux_recording_protocol::{
    RecordingEventEnvelope as ProtocolRecordingEventEnvelope, RecordingEventKind,
    RecordingPayload as ProtocolRecordingPayload,
};
use switchy_uuid::Uuid;

use layout::{LayoutStep, LayoutTree};

type RecordingPayload = ProtocolRecordingPayload<bmux_ipc::Event, bmux_ipc::ErrorCode>;
type RecordingEventEnvelope = ProtocolRecordingEventEnvelope<bmux_ipc::Event, bmux_ipc::ErrorCode>;

const MS: u64 = 1_000_000;

/// Bytes sent within this time of each other were sent at once.
const PASTE_GAP_NS: u64 = 100 * MS;

/// A pane that showed something this recently may not have been done: what it
/// shows next can come before the playbook looks.
const SETTLED_NS: u64 = 100 * MS;

/// Text typed without a longer pause is one `send-keys`.
const TYPING_GAP_NS: u64 = 1_000 * MS;

/// A pause shorter than this is not worth a `sleep`.
const SHORTEST_SLEEP_NS: u64 = 200 * MS;

/// The longest `sleep`: what a program did longer without showing it cannot be
/// told from the user being away.
const LONGEST_SLEEP_NS: u64 = 2_000 * MS;

/// `assert-screen` steps for one pane after one step.
const MAX_ASSERTIONS: usize = 3;

/// What `wait-for` and a playbook allow themselves unless told otherwise.
const DEFAULT_STEP_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_PLAYBOOK_TIMEOUT_MS: u64 = 30_000;

/// What a step of a playbook takes besides waiting, generously.
const STEP_COST_MS: u64 = 1_000;

/// The size of a session that no client gave one, and of panes in recordings
/// that do not say.
const DEFAULT_SIZE: RecordedSize = RecordedSize { cols: 80, rows: 24 };

/// A playbook made from a recording.
pub struct Conversion {
    /// The playbook, in the line-oriented DSL.
    pub playbook: String,
    /// Why it may not do what was recorded, for the user to read.
    pub warnings: Vec<String>,
}

/// Convert a recording's events into a playbook.
#[must_use]
pub fn events_to_playbook(events: &[RecordingEventEnvelope]) -> Conversion {
    let mut warnings = Vec::new();
    let mut sessions: Vec<Session> = Vec::new();
    let mut has_input = false;
    for event in events {
        let Some((session_id, happening)) = happening(event) else {
            continue;
        };
        has_input |= matches!(happening, Happening::Input { .. });
        let index = sessions
            .iter()
            .position(|known| known.id == session_id)
            .unwrap_or_else(|| {
                sessions.push(Session {
                    id: session_id,
                    happenings: Vec::new(),
                });
                sessions.len() - 1
            });
        sessions[index].happenings.push((event.mono_ns, happening));
    }
    // A session nothing happened in was only there when the recording started.
    sessions.retain(Session::did_something);

    let unknown = sessions
        .iter()
        .filter(|session| session.first_layout().is_none())
        .count();
    if unknown > 0 {
        warnings.push(
            "the recording does not say how its panes were laid out, or what size they had: an \
             earlier version of bmux made it, or it was made without server-event. The playbook \
             uses a single 80x24 pane; record again for a complete one"
                .to_string(),
        );
    }
    if !has_input {
        warnings.push(
            "the recording holds no typed input, so the playbook types nothing: it was recorded \
             without input, or nothing was typed"
                .to_string(),
        );
    }
    if sessions.len() > 1 {
        warnings.push(format!(
            "{} sessions were recorded; the playbook runs them one after the other",
            sessions.len()
        ));
    }

    let viewport = sessions.first().map_or(DEFAULT_SIZE, Session::first_size);
    let mut converter = Converter::new(viewport.clone());
    for session in &sessions {
        converter.session(session, &mut warnings);
    }

    let mut lines = vec!["# Auto-generated from recording".to_string()];
    lines.extend(
        warnings
            .iter()
            .map(|warning| format!("# warning: {warning}")),
    );
    lines.push(String::new());
    lines.push(format!(
        "@viewport cols={} rows={}",
        viewport.cols, viewport.rows
    ));
    if converter.budget_ms > DEFAULT_PLAYBOOK_TIMEOUT_MS {
        lines.push(format!("@timeout {}", converter.budget_ms));
    }
    lines.push(String::new());
    lines.append(&mut converter.lines);
    lines.push(String::new());
    Conversion {
        playbook: lines.join("\n"),
        warnings,
    }
}

// ---------------------------------------------------------------------------
// What the recording holds
// ---------------------------------------------------------------------------

/// What an event means for a playbook.
enum Happening {
    Layout(RecordedLayout),
    Closed,
    Input { pane_id: Uuid, data: Vec<u8> },
    Output { pane_id: Uuid, data: Vec<u8> },
}

/// One session's part of the recording, in order, with each event's time.
struct Session {
    id: Uuid,
    happenings: Vec<(u64, Happening)>,
}

fn happening(event: &RecordingEventEnvelope) -> Option<(Uuid, Happening)> {
    if let Some(recorded) = crate::recorded_layout_event(&event.payload) {
        return Some(match recorded {
            RecordedEvent::Layout { value } => (value.session_id, Happening::Layout(value)),
            RecordedEvent::SessionClosed { session_id } => (session_id, Happening::Closed),
        });
    }
    let RecordingPayload::Bytes { data } = &event.payload else {
        return None;
    };
    if data.is_empty() {
        return None;
    }
    let (session_id, pane_id) = (event.session_id?, event.pane_id?);
    let data = data.clone();
    match event.kind {
        RecordingEventKind::PaneInputRaw => Some((session_id, Happening::Input { pane_id, data })),
        RecordingEventKind::PaneOutputRaw => {
            Some((session_id, Happening::Output { pane_id, data }))
        }
        _ => None,
    }
}

impl Session {
    fn layouts(&self) -> impl Iterator<Item = &RecordedLayout> {
        self.happenings.iter().filter_map(|(_, happening)| {
            if let Happening::Layout(layout) = happening {
                Some(layout)
            } else {
                None
            }
        })
    }

    fn first_layout(&self) -> Option<&RecordedLayout> {
        self.layouts().next()
    }

    /// The first size a client gave the session.
    fn first_size(&self) -> RecordedSize {
        self.layouts()
            .find_map(|layout| layout.size.clone())
            .unwrap_or(DEFAULT_SIZE)
    }

    fn did_something(&self) -> bool {
        self.layouts().nth(1).is_some()
            || self.happenings.iter().any(|(_, happening)| {
                matches!(
                    happening,
                    Happening::Input { .. } | Happening::Output { .. }
                )
            })
    }

    /// The layout of a recording that holds none: the pane that was typed into
    /// first, alone.
    fn assumed_layout(&self) -> Option<RecordedLayout> {
        let input = self.happenings.iter().find_map(|(_, happening)| {
            if let Happening::Input { pane_id, .. } = happening {
                Some(*pane_id)
            } else {
                None
            }
        });
        let output = || {
            self.happenings.iter().find_map(|(_, happening)| {
                if let Happening::Output { pane_id, .. } = happening {
                    Some(*pane_id)
                } else {
                    None
                }
            })
        };
        let pane_id = input.or_else(output)?;
        Some(RecordedLayout {
            session_id: self.id,
            size: Some(DEFAULT_SIZE),
            layout: vec![RecordedNode::Pane { pane_id }],
            panes: vec![RecordedPane {
                pane_id,
                size: DEFAULT_SIZE,
                exited: false,
            }],
            floating_pane_ids: Vec::new(),
            focused_pane_id: pane_id,
            zoomed_pane_id: None,
        })
    }
}

// ---------------------------------------------------------------------------
// Following the recording
// ---------------------------------------------------------------------------

/// A pane's screen as the recording shows it.
struct Screen {
    stream: bmux_terminal_grid::TerminalGridStream,
    size: RecordedSize,
    /// The screen when the last step was taken.
    before: Vec<String>,
    /// It got output since.
    changed: bool,
    last_output_ns: u64,
    /// Its first output may be missing: it was there when its session's part
    /// of the recording began, and may show more in the playbook.
    begun_before: bool,
    /// The playbook waited for it to show anything.
    awaited: bool,
}

impl Screen {
    fn new(size: &RecordedSize, begun_before: bool) -> Self {
        let size = RecordedSize {
            cols: size.cols.max(1),
            rows: size.rows.max(1),
        };
        Self {
            stream: bmux_terminal_grid::TerminalGridStream::new(
                size.cols,
                size.rows,
                bmux_terminal_grid::GridLimits::default(),
            )
            .expect("a screen's size is not zero"),
            size,
            before: Vec::new(),
            changed: false,
            last_output_ns: 0,
            begun_before,
            awaited: false,
        }
    }

    fn resize(&mut self, size: &RecordedSize) {
        if self.size != *size
            && size.cols > 0
            && size.rows > 0
            && self.stream.resize(size.cols, size.rows).is_ok()
        {
            self.size = size.clone();
        }
    }

    /// Its lines, without the blank ones at the end.
    fn lines(&self) -> Vec<String> {
        let mut lines = bmux_terminal_grid::visible_text_lines(
            self.stream.grid(),
            0,
            usize::from(self.size.rows),
        );
        for line in &mut lines {
            line.truncate(line.trim_end().len());
        }
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines
    }
}

/// Bytes typed into one pane, not yet written as a step.
struct Typing {
    pane_id: Uuid,
    data: Vec<u8>,
    last_ns: u64,
    /// The pane showed something after the last of them.
    answered: bool,
}

impl Typing {
    /// Whether `data`, typed at `now`, belongs to the same step.
    fn continues_with(&self, pane_id: Uuid, data: &[u8], now: u64) -> bool {
        let gap = now.saturating_sub(self.last_ns);
        let text = |byte: &u8| !byte.is_ascii_control();
        pane_id == self.pane_id
            && if self.data.last().is_some_and(text) && data.first().is_some_and(text) {
                gap < TYPING_GAP_NS
            } else if self.data.last().is_some_and(text) {
                // The key that ends the text: Enter, mostly.
                gap < TYPING_GAP_NS && data.len() == 1
            } else {
                // After a key that does something, what it did comes first.
                gap < PASTE_GAP_NS && !self.answered
            }
    }
}

struct Converter {
    lines: Vec<String>,
    /// The viewport every new session starts with.
    viewport: RecordedSize,
    size: RecordedSize,
    tree: Option<LayoutTree>,
    /// The recording's layout, which `tree` may not be able to follow.
    recorded: Option<LayoutTree>,
    focused: Option<Uuid>,
    screens: BTreeMap<Uuid, Screen>,
    typing: Option<Typing>,
    /// When the last step was taken, if any was.
    last_step_ns: Option<u64>,
    last_output_ns: u64,
    /// What the playbook may take altogether.
    budget_ms: u64,
}

impl Converter {
    const fn new(viewport: RecordedSize) -> Self {
        Self {
            lines: Vec::new(),
            size: RecordedSize {
                cols: viewport.cols,
                rows: viewport.rows,
            },
            viewport,
            tree: None,
            recorded: None,
            focused: None,
            screens: BTreeMap::new(),
            typing: None,
            last_step_ns: None,
            last_output_ns: 0,
            budget_ms: 0,
        }
    }

    fn step(&mut self, line: String) {
        self.lines.push(line);
        self.budget_ms += STEP_COST_MS;
    }

    fn session(&mut self, session: &Session, warnings: &mut Vec<String>) {
        let Some(mut first) = session
            .first_layout()
            .cloned()
            .or_else(|| session.assumed_layout())
        else {
            return;
        };
        // Sized when it is made, as the playbook's sessions are.
        first.size = Some(session.first_size());

        self.size = self.viewport.clone();
        self.tree = None;
        self.focused = None;
        self.screens.clear();
        self.typing = None;
        self.last_step_ns = None;
        self.last_output_ns = 0;
        let mut left_out = 0_usize;

        if !self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.apply_layout(&first, true, warnings);
        for (now, happening) in &session.happenings {
            match happening {
                Happening::Layout(layout) => {
                    if self.differs(layout) {
                        self.finish_step(*now);
                        self.apply_layout(layout, false, warnings);
                        self.last_step_ns = Some(*now);
                    }
                    self.resize_screens(layout);
                    warn_of_unplayable(layout, warnings);
                }
                Happening::Closed => {
                    if now.saturating_sub(self.last_output_ns) >= SHORTEST_SLEEP_NS {
                        self.finish_step(*now);
                    } else {
                        // The output came as the session ended, and closed
                        // with it: there is no time to look at it.
                        self.flush_typing();
                    }
                    return;
                }
                Happening::Input { pane_id, data } => {
                    if !self.has_pane(*pane_id) {
                        left_out += data.len();
                        continue;
                    }
                    if let Some(typing) = &mut self.typing
                        && typing.continues_with(*pane_id, data, *now)
                    {
                        typing.data.extend_from_slice(data);
                        typing.last_ns = *now;
                        typing.answered = false;
                        continue;
                    }
                    self.finish_step(*now);
                    self.await_program(*pane_id);
                    self.typing = Some(Typing {
                        pane_id: *pane_id,
                        data: data.clone(),
                        last_ns: *now,
                        answered: false,
                    });
                }
                Happening::Output { pane_id, data } => {
                    let screen = self
                        .screens
                        .entry(*pane_id)
                        .or_insert_with(|| Screen::new(&size_of(session, *pane_id), false));
                    screen.stream.process(data);
                    screen.changed = true;
                    screen.last_output_ns = *now;
                    self.last_output_ns = *now;
                    if let Some(typing) = &mut self.typing
                        && typing.pane_id == *pane_id
                    {
                        typing.answered = true;
                    }
                }
            }
        }
        let end = session.happenings.last().map_or(0, |(now, _)| *now);
        self.finish_step(end);
        if left_out > 0 {
            warn(
                warnings,
                &format!(
                    "{left_out} typed bytes are left out: they went to panes the playbook cannot \
                     make"
                ),
            );
        }
    }

    fn has_pane(&self, pane_id: Uuid) -> bool {
        self.tree
            .as_ref()
            .is_some_and(|tree| tree.index_of(pane_id).is_some())
    }

    /// ` pane=N`, or nothing for the only pane.
    fn pane_argument(&self, pane_id: Uuid) -> Option<String> {
        let tree = self.tree.as_ref()?;
        let index = tree.index_of(pane_id)?;
        Some(if tree.len() > 1 {
            format!(" pane={index}")
        } else {
            String::new()
        })
    }

    // -- Layout -------------------------------------------------------------

    /// Whether `layout` needs a step to get to.
    fn differs(&self, layout: &RecordedLayout) -> bool {
        layout.size.as_ref().is_some_and(|size| *size != self.size)
            || Some(layout.focused_pane_id) != self.focused
            || LayoutTree::from_recorded(&layout.layout) != self.recorded
    }

    fn apply_layout(
        &mut self,
        layout: &RecordedLayout,
        new_session: bool,
        warnings: &mut Vec<String>,
    ) {
        let wanted = LayoutTree::from_recorded(&layout.layout);
        if new_session {
            self.step("new-session".to_string());
            self.tree = wanted.as_ref().map(LayoutTree::first_pane_alone);
            self.focused = self.tree.as_ref().map(LayoutTree::first_pane);
        }
        if let Some(size) = &layout.size
            && *size != self.size
        {
            self.step(format!(
                "resize-viewport cols={} rows={}",
                size.cols, size.rows
            ));
            self.size = size.clone();
        }
        if let (Some(tree), Some(wanted)) = (&mut self.tree, &wanted) {
            let steps = tree.steps_to(wanted);
            let same = tree == wanted;
            for step in &steps {
                self.layout_step(step);
            }
            if !same {
                warn(
                    warnings,
                    "the playbook cannot make every recorded split: some panes have another place \
                     or size than in the recording",
                );
            }
        }
        if self.focused != Some(layout.focused_pane_id)
            && let Some(index) = self
                .tree
                .as_ref()
                .and_then(|tree| tree.index_of(layout.focused_pane_id))
        {
            self.step(format!("focus-pane target={index}"));
        }
        self.recorded = wanted;
        // What was focused, even where the playbook cannot: it is asked once.
        self.focused = Some(layout.focused_pane_id);
        for pane in &layout.panes {
            if new_session || self.has_pane(pane.pane_id) {
                self.screens
                    .entry(pane.pane_id)
                    .or_insert_with(|| Screen::new(&pane.size, new_session));
            }
        }
        self.screens
            .retain(|pane_id, _| layout.panes.iter().any(|pane| pane.pane_id == *pane_id));
    }

    fn layout_step(&mut self, step: &LayoutStep) {
        match *step {
            LayoutStep::Close { pane_id, index } => {
                self.step(format!("close-pane target={index}"));
                if self.focused == Some(pane_id) {
                    // Which of several gets it is the pane runtime's choice.
                    self.focused = self
                        .tree
                        .as_ref()
                        .filter(|tree| tree.len() == 1)
                        .map(LayoutTree::first_pane);
                }
            }
            LayoutStep::Split {
                target,
                index,
                direction,
                ratio_percent,
                pane_id,
            } => {
                if self.focused != Some(target) {
                    self.step(format!("focus-pane target={index}"));
                }
                let ratio = if ratio_percent == 50 {
                    String::new()
                } else {
                    format!(" ratio={:.2}", f64::from(ratio_percent) / 100.0)
                };
                self.step(format!("split-pane direction={}{ratio}", direction.name()));
                self.focused = Some(pane_id);
            }
        }
    }

    /// Give each screen its pane's size; what that alone changes is not output.
    fn resize_screens(&mut self, layout: &RecordedLayout) {
        for pane in &layout.panes {
            if let Some(screen) = self.screens.get_mut(&pane.pane_id)
                && screen.size != pane.size
            {
                screen.resize(&pane.size);
                if !screen.changed {
                    screen.before = screen.lines();
                }
            }
        }
    }

    // -- Input and output -----------------------------------------------------

    /// Write the typing so far, then wait for what the screens show at `now`.
    fn finish_step(&mut self, now: u64) {
        self.flush_typing();
        self.barrier(now);
    }

    /// Before the first input to a pane that was there when the recording began
    /// and has not shown anything since: wait until its program shows itself.
    fn await_program(&mut self, pane_id: Uuid) {
        let Some(pane) = self.pane_argument(pane_id) else {
            return;
        };
        if let Some(screen) = self.screens.get_mut(&pane_id)
            && screen.begun_before
            && !std::mem::replace(&mut screen.awaited, true)
        {
            self.step(format!("wait-for pattern='\\S'{pane}"));
        }
    }

    fn flush_typing(&mut self) {
        let Some(typing) = self.typing.take() else {
            return;
        };
        let target = if self.focused == Some(typing.pane_id) {
            String::new()
        } else {
            self.pane_argument(typing.pane_id).unwrap_or_default()
        };
        for keys in escaped_keys(&typing.data) {
            self.step(format!("send-keys keys='{keys}'{target}"));
        }
        self.last_step_ns = Some(typing.last_ns);
    }

    /// Wait until the playbook's panes show what the recording's show now, and
    /// check the lines that are new. Without output to wait for, sleep as long
    /// as it takes.
    fn barrier(&mut self, now: u64) {
        let since = self.last_step_ns.unwrap_or(now);
        let answer_ns = self.last_output_ns.saturating_sub(since);
        // A pane may show something before the layout that has it is recorded.
        let changed: Vec<(Uuid, String)> = self
            .screens
            .iter()
            .filter(|(_, screen)| screen.changed)
            .filter_map(|(pane_id, _)| Some((*pane_id, self.pane_argument(*pane_id)?)))
            .collect();
        let had_output = !changed.is_empty();
        let mut waits = Vec::new();
        let mut checks = Vec::new();
        for (pane_id, pane) in changed {
            let Some(screen) = self.screens.get_mut(&pane_id) else {
                continue;
            };
            screen.changed = false;
            let lines = screen.lines();
            let before = std::mem::replace(&mut screen.before, lines.clone());
            let shortest = if std::mem::take(&mut screen.begun_before) {
                2
            } else {
                1
            };
            if let Some(count) = new_ending(&before, &lines, shortest) {
                let ending = lines.len() - count;
                let settled = now.saturating_sub(screen.last_output_ns) >= SETTLED_NS;
                waits.push(format!(
                    "wait-for pattern='{}'{pane}",
                    ending_pattern(&lines[ending..], settled)
                ));
                checks.extend(assertions(&before, &lines[..ending], &pane));
            }
        }
        if waits.is_empty() {
            let pause = if had_output {
                answer_ns
            } else {
                now.saturating_sub(since)
            };
            if pause >= SHORTEST_SLEEP_NS {
                let ms = pause.min(LONGEST_SLEEP_NS) / MS;
                self.step(format!("sleep ms={ms}"));
                self.budget_ms += ms;
            }
            return;
        }
        // The playbook's machine may be slower than the recorded one.
        let timeout_ms = (answer_ns / MS).saturating_mul(3);
        let timeout = if timeout_ms > DEFAULT_STEP_TIMEOUT_MS {
            self.budget_ms += timeout_ms;
            format!(" timeout={timeout_ms}")
        } else {
            String::new()
        };
        for wait in waits {
            self.step(format!("{wait}{timeout}"));
        }
        for check in checks {
            self.step(check);
        }
    }
}

/// The first size the recording gives a pane.
fn size_of(session: &Session, pane_id: Uuid) -> RecordedSize {
    session
        .layouts()
        .flat_map(|layout| &layout.panes)
        .find(|pane| pane.pane_id == pane_id)
        .map_or(DEFAULT_SIZE, |pane| pane.size.clone())
}

/// Say what of a layout no step of a playbook makes.
fn warn_of_unplayable(layout: &RecordedLayout, warnings: &mut Vec<String>) {
    if !layout.floating_pane_ids.is_empty() {
        warn(
            warnings,
            "floating panes were recorded; the playbook has none",
        );
    }
    if layout.zoomed_pane_id.is_some() {
        warn(
            warnings,
            "a pane was zoomed; the playbook leaves it at its usual size",
        );
    }
}

fn warn(warnings: &mut Vec<String>, warning: &str) {
    if !warnings.iter().any(|known| known == warning) {
        warnings.push(warning.to_string());
    }
}

// ---------------------------------------------------------------------------
// Waiting and checking
// ---------------------------------------------------------------------------

/// `line` with each number as one `0`: numbers differ from run to run.
fn without_numbers(line: &str) -> String {
    let mut result = String::with_capacity(line.len());
    for ch in line.chars() {
        if !ch.is_ascii_digit() {
            result.push(ch);
        } else if !result.ends_with('0') {
            result.push('0');
        }
    }
    result
}

/// How many of the last `lines` (at least `shortest`, if there are) tell this
/// screen from the one `before`; `None` if it ended the same way.
fn new_ending(before: &[String], lines: &[String], shortest: usize) -> Option<usize> {
    let before: Vec<String> = before.iter().map(|line| without_numbers(line)).collect();
    let lines: Vec<String> = lines.iter().map(|line| without_numbers(line)).collect();
    let already = |count: usize| {
        let ending = &lines[lines.len() - count..];
        before.len() >= count
            && before[before.len() - count].ends_with(ending[0].trim_start())
            && before[before.len() - count + 1..] == ending[1..]
    };
    (shortest.min(lines.len()).max(1)..=lines.len())
        .find(|count| !already(*count) && !lines[lines.len() - count].trim().is_empty())
}

/// A regex for a screen that ends with `lines`, or that has them, if it was not
/// `settled`.
fn ending_pattern(lines: &[String], settled: bool) -> String {
    let mut pattern = lines
        .iter()
        .enumerate()
        .map(|(index, line)| robust_pattern(if index == 0 { line.trim_start() } else { line }))
        .collect::<Vec<_>>()
        .join("\\n");
    if settled {
        pattern.push('$');
    }
    pattern
}

/// `assert-screen` steps for the last of `lines` that were not there `before`.
fn assertions(before: &[String], lines: &[String], pane: &str) -> Vec<String> {
    let mut assertions: Vec<String> = lines
        .iter()
        .rev()
        .filter(|line| !before.contains(line))
        .map(|line| line.trim())
        // Numbers alone, and scraps, say nothing.
        .filter(|line| line.chars().filter(|ch| ch.is_alphabetic()).count() >= 3)
        .take(MAX_ASSERTIONS)
        .map(|line| {
            // `${` would name a variable, and a backslash could hide a quote.
            if line.contains(|ch: char| ch.is_ascii_digit() || ch == '\\') || line.contains("${") {
                format!("assert-screen matches='{}'{pane}", robust_pattern(line))
            } else {
                format!(
                    "assert-screen contains='{}'{pane}",
                    line.replace('\'', "\\'")
                )
            }
        })
        .collect();
    assertions.reverse();
    assertions
}

/// Build a regex from a screen line, for a quoted value of the DSL. Numbers
/// match any number.
fn robust_pattern(line: &str) -> String {
    let mut result = String::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '0'..='9' => {
                while chars.peek().is_some_and(char::is_ascii_digit) {
                    chars.next();
                }
                result.push_str("\\d+");
            }
            // The DSL reads a backslash before a quote as that quote.
            '\\' => result.push_str("\\x5c"),
            '\'' => result.push_str("\\x27"),
            '"' => result.push_str("\\x22"),
            '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' => {
                result.push('\\');
                result.push(ch);
            }
            _ => result.push(ch),
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// `data` as the values of `send-keys keys='...'` steps: one, unless it needs
/// more to keep the playbook from reading `${` as a variable.
fn escaped_keys(data: &[u8]) -> Vec<String> {
    let mut keys = vec![String::new()];
    // `$${` stands for `${`, but only text of plain ASCII survives that.
    let ascii = data.is_ascii();
    for (index, &byte) in data.iter().enumerate() {
        let variable = byte == b'{' && index > 0 && data[index - 1] == b'$';
        if variable && !ascii {
            keys.push(String::new());
        }
        let result = keys.last_mut().expect("there is always one");
        if byte == b'$' && ascii && data.get(index + 1) == Some(&b'{') {
            result.push('$');
        }
        match byte {
            b'\r' => result.push_str("\\r"),
            b'\n' => result.push_str("\\n"),
            b'\t' => result.push_str("\\t"),
            // Not `\\`: before a quote, the DSL would take its second half
            // for the quote's.
            b'\\' => result.push_str("\\x5c"),
            b'\'' => result.push_str("\\'"),
            0x1b => result.push_str("\\e"),
            0x20..=0x7e => result.push(char::from(byte)),
            _ => write!(result, "\\x{byte:02x}").expect("a string takes any text"),
        }
    }
    keys
}

#[cfg(test)]
mod tests;
