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
//! Large pastes reach a pane in several inputs. An event between two of them would be taken as
//! pasted text, so it waits for the paste's end ([`PasteWatch`]).

use super::{PaneRuntimeCommand, PaneRuntimeHost, SessionRuntimeManager};
use bmux_attach_layout_protocol::AttachFocusTarget;
use bmux_session_models::ClientId;
use std::collections::BTreeSet;
use std::io::{self, Write};
use switchy_async::sync::mpsc;
use switchy_thread::sync::{Mutex, Weak};

const FOCUS_IN: &[u8] = b"\x1b[I";
const FOCUS_OUT: &[u8] = b"\x1b[O";
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// One pane's focus, and what its program hears of it.
pub(super) struct FocusEvents {
    state: Mutex<FocusState>,
    /// The pane's input queue. Changes are queued with `state` locked, so they arrive in order.
    input: mpsc::UnboundedSender<PaneRuntimeCommand>,
}

#[derive(Default)]
struct FocusState {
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
        }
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
    use switchy_thread::sync::Arc;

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
