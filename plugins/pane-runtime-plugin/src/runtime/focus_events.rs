//! Telling a pane's program when the pane gains and loses focus (mode 1004).
//!
//! A pane has focus while a focused client has it as its focused pane: the pane that client's
//! keys go to. A client is focused unless its terminal reported otherwise, so terminals that
//! report nothing count as focused.
//!
//! Focus follows from the sessions' focused panes, their floating panes and their attached
//! clients. These change under the manager's lock only, which looks again before it is released
//! (see [`SessionRuntimeManager::update_pane_focus`]): a program hears that its pane, its tab or a
//! client's attachment gave it focus before any key typed with it. That a client's terminal gained
//! focus comes from the clients plugin, and a key typed right then can be ahead of it.
//!
//! The pane's program also hears here when the colors it is shown in change (mode 2031), and
//! queries for them are answered with what was last said here. A pane is shown in the colors of
//! the client that last used its session; without one it keeps what it has. Two clients with
//! different colors may take turns, and someone may leaf through themes: a program is told once
//! the colors stayed for [`COLORS_SETTLE`], and only if they are not those it knows.
//!
//! Large pastes reach a pane in several inputs. An event between two of them would be taken as
//! pasted text, so it waits for the paste's end ([`PasteWatch`]).

use super::{PaneRuntimeCommand, PaneRuntimeHost, SessionRuntimeManager};
use bmux_attach_layout_protocol::AttachFocusTarget;
use bmux_pane_runtime_state::SessionRuntimeError;
use bmux_session_models::ClientId;
use bmux_terminal_protocol::{ReportedColors, color_scheme_report};
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::time::Duration;
use switchy_async::sync::mpsc;
use switchy_thread::sync::atomic::{AtomicU64, Ordering};
use switchy_thread::sync::{Arc, Mutex, Weak};

const FOCUS_IN: &[u8] = b"\x1b[I";
const FOCUS_OUT: &[u8] = b"\x1b[O";
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// One pane's focus, and what its program hears of it.
pub(super) struct FocusEvents {
    state: Mutex<FocusState>,
    /// The pane's input queue. Changes are queued with `state` locked, so they arrive in order.
    input: mpsc::UnboundedSender<PaneRuntimeCommand>,
    /// Counts the changes of the state's colors, so that the reader need not lock to know.
    colors_revision: AtomicU64,
}

/// How long colors stay before a program hears of them. Its queries are answered at once.
const COLORS_SETTLE: Duration = Duration::from_millis(400);

/// The colors of a pane, and what its program hears of them.
#[derive(Default)]
struct PaneColors {
    /// What the pane is shown in; `None` until a client says.
    shown: Option<Arc<ReportedColors>>,
    /// The program set mode 2031, and whether its terminal is dark.
    subscribed: Option<bool>,
    /// Those the program knows of: when it subscribed, then what it was told.
    known: Option<Arc<ReportedColors>>,
    /// A change waits to settle.
    settling: bool,
    /// A change the program could not be told yet.
    held: bool,
}

#[derive(Default)]
struct FocusState {
    colors: PaneColors,
    focused: bool,
    /// The program's mode 1004.
    wanted: bool,
    /// What the program was told since it set the mode.
    told: Option<bool>,
    /// The change its program could not be told yet.
    held: Option<bool>,
    paste: Paste,
}

/// The paste a program is written.
#[derive(Default)]
struct Paste {
    /// The program's mode 2004: it reads pastes between markers.
    bracketed: bool,
    /// The start of a paste was written, and not its end.
    open: bool,
    /// How much of the next marker the last bytes written are.
    matched: usize,
}

impl FocusEvents {
    pub(super) fn new(input: mpsc::UnboundedSender<PaneRuntimeCommand>) -> Self {
        Self {
            state: Mutex::default(),
            input,
            colors_revision: AtomicU64::new(0),
        }
    }

    /// The pane is shown in `colors`, or still is.
    fn set_colors(&self, colors: &Arc<ReportedColors>) {
        if let Ok(mut state) = self.state.lock()
            && !state
                .colors
                .shown
                .as_ref()
                .is_some_and(|now| Arc::ptr_eq(now, colors) || now == colors)
        {
            state.colors.shown = Some(Arc::clone(colors));
            self.colors_revision.fetch_add(1, Ordering::Release);
            // One whose mode is not known yet has not asked either.
            if state.colors.subscribed.is_some() && !state.colors.settling {
                state.colors.settling = true;
                let _ = self.input.send(PaneRuntimeCommand::ColorsChanged);
            }
        }
    }

    /// Wait until the pane's colors stay as they are, then queue telling its program.
    pub(super) async fn settle_colors(pane: Weak<Self>) {
        let revision = || Some(pane.upgrade()?.colors_revision.load(Ordering::Acquire));
        let mut before = revision();
        while before.is_some() {
            bmux_plugin_sdk::rt::time::sleep(COLORS_SETTLE).await;
            let now = revision();
            if now == before {
                break;
            }
            before = now;
        }
        if let Some(pane) = pane.upgrade() {
            pane.colors_settled();
        }
    }

    fn colors_settled(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.colors.settling = false;
            let _ = self.input.send(PaneRuntimeCommand::Colors);
        }
    }

    /// The colors the pane is shown in, when they changed since `seen`.
    pub(super) fn colors_since(&self, seen: &mut u64) -> Option<ReportedColors> {
        let revision = self.colors_revision.load(Ordering::Acquire);
        if revision == *seen {
            return None;
        }
        *seen = revision;
        self.state.lock().ok()?.colors.shown.as_deref().cloned()
    }

    /// The program's mode 2031, as its output left it. Unlike with focus, one that sets it asks
    /// for what there is itself (`CSI ? 996 n`).
    pub(super) fn set_color_updates(&self, wanted: bool, dark: bool) {
        if let Ok(mut state) = self.state.lock() {
            let colors = &mut state.colors;
            if wanted && colors.subscribed.is_none() {
                colors.known.clone_from(&colors.shown);
            }
            colors.subscribed = wanted.then_some(dark);
        }
    }

    /// What to write for a change of colors, held back as [`Self::event`] is.
    pub(super) fn colors_event(&self, stalled: bool) -> Option<&'static [u8]> {
        let mut state = self.state.lock().ok()?;
        let waits = stalled || state.paste.open;
        let colors = &mut state.colors;
        let news = colors.subscribed.filter(|_| colors.known != colors.shown);
        colors.held = news.is_some() && waits;
        let dark = news.filter(|_| !waits)?;
        colors.known.clone_from(&colors.shown);
        let dark = colors
            .shown
            .as_ref()
            .and_then(|colors| colors.is_dark())
            .unwrap_or(dark);
        Some(color_scheme_report(dark))
    }

    /// The pane gained or lost focus, or still has what it had.
    fn set_focused(&self, focused: bool) {
        if let Ok(mut state) = self.state.lock()
            && std::mem::replace(&mut state.focused, focused) != focused
            && state.wanted
        {
            self.queue(focused);
        }
    }

    /// The program's modes 1004 and 2004, as its output left them. A program that sets 1004 is
    /// told the focus the pane has now, as VTE and Ghostty do: one started in the background
    /// could not know.
    pub(super) fn set_modes(&self, wanted: bool, brackets_pastes: bool) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.paste.bracketed = brackets_pastes;
        if !brackets_pastes {
            // A paste whose end never came does not hold events back from the next program.
            state.paste = Paste::default();
            self.queue_held(&mut state);
        }
        if std::mem::replace(&mut state.wanted, wanted) != wanted && wanted {
            state.told = None;
            self.queue(state.focused);
        }
    }

    fn queue(&self, focused: bool) {
        // A pane that ended takes no input.
        let _ = self.input.send(PaneRuntimeCommand::Focus(focused));
    }

    fn queue_held(&self, state: &mut FocusState) {
        // The focus the pane has now: a change newer than the one held may be queued already.
        if state.held.take().is_some() {
            self.queue(state.focused);
        }
        if std::mem::take(&mut state.colors.held) {
            let _ = self.input.send(PaneRuntimeCommand::Colors);
        }
    }

    /// What to write for a queued change, if anything. It is held back while a paste is under
    /// way, and while the program does not read (`stalled`): the start of a paste may be waiting.
    pub(super) fn event(&self, focused: bool, stalled: bool) -> Option<&'static [u8]> {
        let mut state = self.state.lock().ok()?;
        state.held = (state.wanted && (stalled || state.paste.open)).then_some(focused);
        if !state.wanted || state.held.is_some() || state.told == Some(focused) {
            return None;
        }
        state.told = Some(focused);
        Some(if focused { FOCUS_IN } else { FOCUS_OUT })
    }

    /// The program reads again: queue the change held back, unless a paste still holds it.
    pub(super) fn resumed(&self) {
        if let Ok(mut state) = self.state.lock()
            && !state.paste.open
        {
            self.queue_held(&mut state);
        }
    }

    /// `bytes` were written to the program.
    fn written(&self, bytes: &[u8]) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if !state.paste.bracketed {
            return;
        }
        for &byte in bytes {
            let paste = &mut state.paste;
            let marker = if paste.open { PASTE_END } else { PASTE_START };
            paste.matched = if byte == marker[paste.matched] {
                paste.matched + 1
            } else {
                usize::from(byte == marker[0])
            };
            if paste.matched == marker.len() {
                paste.matched = 0;
                paste.open = !paste.open;
                if !paste.open {
                    self.queue_held(&mut state);
                }
            }
        }
    }
}

/// A pane's terminal writer, which sees the pastes written through it.
pub(super) struct PasteWatch<W> {
    writer: W,
    /// Weak, as the pane's input queue closes once nobody else can send to it.
    focus: Weak<FocusEvents>,
}

impl<W: Write> PasteWatch<W> {
    pub(super) const fn new(writer: W, focus: Weak<FocusEvents>) -> Self {
        Self { writer, focus }
    }
}

impl<W: Write> Write for PasteWatch<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.writer.write(bytes)?;
        if let Some(focus) = self.focus.upgrade() {
            focus.written(&bytes[..count]);
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl SessionRuntimeManager {
    /// Tell every pane the colors it is shown in. Only changes reach their programs.
    pub(super) fn update_pane_colors(&self) {
        if self.client_colors.is_empty() {
            return;
        }
        for runtime in self.runtimes.values() {
            // Every client that uses the session owns it in turn, whatever sizes it.
            let owner = runtime.viewport_sizing.owner();
            if let Some(colors) = owner.and_then(|client| self.client_colors.get(&client)) {
                for pane in runtime.panes.values() {
                    pane.focus_events.set_colors(colors);
                }
            }
        }
    }

    /// Tell every pane whether it has focus. Only changes reach their programs.
    pub(super) fn update_pane_focus(&self) {
        let mut focused = BTreeSet::new();
        for (session_id, runtime) in &self.runtimes {
            for client in &runtime.attached_clients {
                // Who may not type (an observer, a read-only client) only watches.
                if self.unfocused_clients.contains(client)
                    || crate::handlers::attach_commands::input_denied(&self.host, *client)
                {
                    continue;
                }
                if let Ok(scene) = self.build_attach_scene_for_client(*session_id, *client)
                    && let AttachFocusTarget::Pane { pane_id } = scene.focus
                {
                    focused.insert(pane_id);
                }
            }
        }
        for (pane_id, pane) in self.runtimes.values().flat_map(|runtime| &runtime.panes) {
            pane.focus_events.set_focused(focused.contains(pane_id));
        }
    }

    /// Take which attached clients are focused, as the clients plugin publishes it.
    ///
    /// A client it lists neither way is just attaching or just leaving. One still attached here
    /// keeps what it had: one leaving unfocused must not gain focus on its way out.
    pub(super) fn set_client_focus(&mut self, focused: &[ClientId], unfocused: &[ClientId]) {
        let mut next: BTreeSet<_> = unfocused.iter().copied().collect();
        next.extend(self.unfocused_clients.iter().filter(|client| {
            !focused.contains(client)
                && self
                    .runtimes
                    .values()
                    .any(|runtime| runtime.attached_clients.contains(client))
        }));
        self.unfocused_clients = next;
        self.update_pane_focus();
    }

    /// Nobody says which clients are focused (the clients plugin is not running): all are.
    fn forget_client_focus(&mut self) {
        self.unfocused_clients.clear();
        self.update_pane_focus();
    }
}

/// Take which attached clients are focused and which are not; `None` while nobody says.
pub(crate) fn set_client_focus(
    host: &PaneRuntimeHost,
    clients: Option<(&[ClientId], &[ClientId])>,
) {
    let _ = super::with_viewport_manager(host, |manager| {
        match clients {
            Some((focused, unfocused)) => manager.set_client_focus(focused, unfocused),
            None => manager.forget_client_focus(),
        }
        Ok(())
    });
}

/// Take what an attached client draws panes in.
pub(crate) fn set_client_colors(
    host: &PaneRuntimeHost,
    client: ClientId,
    colors: &ReportedColors,
    chosen: bool,
) -> Result<(), SessionRuntimeError> {
    super::with_viewport_manager(host, |manager| {
        let attached: BTreeSet<_> = manager
            .runtimes
            .values()
            .flat_map(|runtime| runtime.attached_clients.iter().copied())
            .collect();
        manager
            .client_colors
            .retain(|client, _| attached.contains(client));
        if !attached.contains(&client) {
            return Err(SessionRuntimeError::NotAttached);
        }
        let colors = if chosen {
            colors.over(&manager.reported_colors)
        } else {
            manager.reported_colors.over(colors)
        };
        manager.client_colors.insert(client, Arc::new(colors));
        Ok(())
    })
}

/// Look again at who has focus, after a client may no longer type.
pub(crate) fn client_restricted(host: &PaneRuntimeHost) {
    let _ = super::with_viewport_manager(host, |manager| {
        manager.update_pane_focus();
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that subscribed hears of a change of its colors once, when it settled, and never
    /// inside a paste; one that did not is only answered in them.
    #[test]
    fn a_change_of_colors_is_told_to_who_asked() {
        let (input, mut queued) = mpsc::unbounded_channel();
        let told = Arc::new(FocusEvents::new(input));
        let mut writer = PasteWatch::new(io::sink(), Arc::downgrade(&told));
        let mut heard = || {
            let mut heard = Vec::new();
            while let Ok(command) = queued.try_recv() {
                match command {
                    // As once the time to settle is over.
                    PaneRuntimeCommand::ColorsChanged => told.colors_settled(),
                    PaneRuntimeCommand::Colors => heard.extend(told.colors_event(false)),
                    _ => panic!("only colors change"),
                }
            }
            heard
        };
        let ground = |background| {
            Arc::new(ReportedColors {
                background: Some(background),
                ..ReportedColors::default()
            })
        };
        let mut seen = 0;
        assert_eq!(told.colors_since(&mut seen), None);
        told.set_colors(&ground([250; 3]));
        assert!(heard().is_empty(), "it did not ask");
        assert_eq!(
            told.colors_since(&mut seen).unwrap().background,
            Some([250; 3])
        );
        assert_eq!(told.colors_since(&mut seen), None);

        told.set_modes(false, true);
        told.set_color_updates(true, false);
        told.set_colors(&ground([250; 3]));
        assert!(heard().is_empty(), "nothing changed");
        told.set_colors(&ground([10; 3]));
        assert_eq!(heard(), [color_scheme_report(true)]);
        told.set_colors(&ground([250; 3]));
        told.set_colors(&ground([10; 3]));
        assert!(heard().is_empty(), "another client was only here for a moment");

        writer.write_all(PASTE_START).unwrap();
        told.set_colors(&ground([240; 3]));
        assert!(heard().is_empty(), "held");
        writer.write_all(PASTE_END).unwrap();
        assert_eq!(heard(), [color_scheme_report(false)]);
    }

    /// Focus that comes back while a paste holds its loss is the last a program hears of, also
    /// when the paste ends before the pane's input task saw the change.
    #[test]
    fn a_held_loss_of_focus_does_not_follow_a_newer_gain() {
        let (input, mut queued) = mpsc::unbounded_channel();
        let focus = Arc::new(FocusEvents::new(input));
        let mut writer = PasteWatch::new(io::sink(), Arc::downgrade(&focus));
        let mut told = || {
            let mut told = Vec::new();
            while let Ok(PaneRuntimeCommand::Focus(focused)) = queued.try_recv() {
                told.extend(focus.event(focused, false));
            }
            told
        };
        focus.set_focused(true);
        focus.set_modes(true, true);
        assert_eq!(told(), [FOCUS_IN]);

        writer.write_all(PASTE_START).unwrap();
        focus.set_focused(false);
        assert!(told().is_empty(), "held");
        focus.set_focused(true);
        writer.write_all(PASTE_END).unwrap();
        assert!(told().is_empty(), "it has the focus it was told of");

        focus.set_focused(false);
        assert_eq!(told(), [FOCUS_OUT]);
    }
}
