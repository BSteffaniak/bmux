//! The window's title: what the focused pane's program calls itself (`OSC 0`/`OSC 2`), in the
//! tab this window shows.
//!
//! The tabs plugin forwards each tab's status (its focused pane's title, running command and
//! directory) and this client's own tab selection to the attachment's presentation event bus;
//! the window follows both from the attach thread and picks up the result on its next wake.

use std::sync::{Arc, Mutex};

use bmux_tabs_plugin_api::{tabs_local_view, tabs_status};

/// The title a window shows when nothing better is known.
pub const DEFAULT_TITLE: &str = "Bterm";

/// The most characters of a title the window shows.
const MAX_TITLE_CHARS: usize = 256;

/// The title for the tab `selected` among `tabs`: its focused pane's title, else what runs
/// in it, else its directory's name; `None` when the tab is unknown or says nothing.
#[must_use]
pub fn tab_title(
    tabs: &tabs_status::TabStatusSnapshot,
    selected: Option<switchy_uuid::Uuid>,
) -> Option<String> {
    let selected = selected?;
    let tab = tabs.tabs.iter().find(|tab| tab.tab_id == selected)?;
    let directory = || {
        tab.cwd.as_deref().map(|cwd| {
            let trimmed = cwd.trim_end_matches('/');
            trimmed
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or(cwd)
                .to_string()
        })
    };
    let title = tab
        .title
        .clone()
        .filter(|title| !title.trim().is_empty())
        .or_else(|| tab.running_command.clone())
        .or_else(|| tab.shell_command.clone())
        .or_else(directory)?;
    let title: String = title
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_TITLE_CHARS)
        .collect();
    (!title.trim().is_empty()).then_some(title)
}

/// A title changed by the attach thread, for the window to take.
#[derive(Clone, Default)]
pub struct TitleSlot(Arc<Mutex<Option<String>>>);

impl TitleSlot {
    fn set(&self, title: String) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(title);
    }

    /// The title set since the last call, if any.
    pub fn take(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

/// Follow the tab status and this client's tab selection on `events`, putting each new title
/// in `slot` and calling `wake`. Runs as a task of the attachment's runtime until either
/// channel closes; does nothing outside a runtime.
pub fn follow(
    events: &bmux_cli::attach::EventBus,
    slot: TitleSlot,
    wake: impl Fn() + Send + 'static,
) {
    if !bmux_plugin_sdk::rt::runtime_available() {
        return;
    }
    let status_kind = &tabs_status::STATE_KIND;
    let mut status = match events.subscribe_state::<tabs_status::TabStatusSnapshot>(status_kind) {
        Ok((_, feed)) => feed,
        Err(_) => {
            // Not forwarded yet: hold the channel so the forwarded state lands in it.
            events.register_state_channel(
                status_kind.clone(),
                tabs_status::TabStatusSnapshot {
                    tabs: Vec::new(),
                    now_ms: 0,
                    revision: 0,
                },
            );
            match events.subscribe_state::<tabs_status::TabStatusSnapshot>(status_kind) {
                Ok((_, feed)) => feed,
                Err(_) => return,
            }
        }
    };
    let selection_kind = &tabs_local_view::STATE_KIND;
    let mut selection =
        match events.subscribe_state::<tabs_local_view::TabSelection>(selection_kind) {
            Ok((_, feed)) => feed,
            Err(_) => {
                events.register_state_channel(
                    selection_kind.clone(),
                    tabs_local_view::TabSelection { context_id: None },
                );
                match events.subscribe_state::<tabs_local_view::TabSelection>(selection_kind) {
                    Ok((_, feed)) => feed,
                    Err(_) => return,
                }
            }
        };
    let _task = bmux_plugin_sdk::rt::spawn_named("bterm-window-title", async move {
        let mut shown: Option<String> = None;
        loop {
            let title = tab_title(
                &status.borrow_and_update(),
                selection.borrow_and_update().context_id,
            )
            .unwrap_or_else(|| DEFAULT_TITLE.to_string());
            if shown.as_ref() != Some(&title) {
                slot.set(title.clone());
                shown = Some(title);
                wake();
            }
            switchy_async::select! {
                changed = status.changed() => if changed.is_err() { return },
                changed = selection.changed() => if changed.is_err() { return },
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_uuid::Uuid;

    fn tab(id: u128) -> tabs_status::TabStatus {
        tabs_status::TabStatus {
            tab_id: Uuid::from_u128(id),
            panes: 1,
            running_command: None,
            cwd: None,
            title: None,
            git: None,
            last_exit: None,
            output_at_ms: None,
            attention_at_ms: None,
            attention: None,
            agent: None,
            state: tabs_status::TabState::Idle,
            state_since_ms: None,
            shell_command: None,
            apps: Vec::new(),
        }
    }

    #[test]
    fn the_title_is_the_shown_tabs_program_title_then_command_then_directory() {
        let mut first = tab(1);
        first.title = Some("vim notes.md".into());
        first.running_command = Some("vim".into());
        let mut second = tab(2);
        second.running_command = Some("cargo build".into());
        let mut third = tab(3);
        third.cwd = Some("/home/me/project/".into());
        let snapshot = tabs_status::TabStatusSnapshot {
            tabs: vec![first, second, third, tab(4)],
            now_ms: 0,
            revision: 1,
        };
        let title = |id| tab_title(&snapshot, Some(Uuid::from_u128(id)));
        assert_eq!(title(1).as_deref(), Some("vim notes.md"));
        assert_eq!(title(2).as_deref(), Some("cargo build"));
        assert_eq!(title(3).as_deref(), Some("project"));
        assert_eq!(title(4), None);
        assert_eq!(title(9), None);
        assert_eq!(tab_title(&snapshot, None), None);
    }

    #[test]
    fn titles_are_plain_and_bounded() {
        let mut only = tab(1);
        only.title = Some(format!("a\x1b[31mb{}", "x".repeat(400)));
        let snapshot = tabs_status::TabStatusSnapshot {
            tabs: vec![only],
            now_ms: 0,
            revision: 1,
        };
        let title = tab_title(&snapshot, Some(Uuid::from_u128(1))).unwrap();
        assert!(title.starts_with("a[31mb"));
        assert_eq!(title.chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn a_slot_hands_each_title_over_once() {
        let slot = TitleSlot::default();
        assert_eq!(slot.take(), None);
        slot.set("one".into());
        slot.set("two".into());
        assert_eq!(slot.take().as_deref(), Some("two"));
        assert_eq!(slot.take(), None);
    }
}
