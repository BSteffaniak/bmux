//! Sessions in words.

use std::path::Path;

use bmux_start_screen::{Session, SessionState};

use crate::{Open, Tab};

/// The workspace everybody has, which says nothing where it is the only one.
const DEFAULT_WORKSPACE: &str = "default";

/// What only its owner knows of a session.
pub struct Shown<'a> {
    /// What the start screen knows it by.
    pub id: String,
    pub state: SessionState,
    /// As [`Session::moves`].
    pub moves: Option<usize>,
    /// Folders in it are shown from there.
    pub home: Option<&'a Path>,
}

/// `open` as the start screen shows it at `now`, in milliseconds of the epoch.
#[must_use]
pub fn card(open: &Open, shown: Shown<'_>, now: u64) -> Session {
    let named = |tab: &Tab| {
        tab.workspace
            .as_deref()
            .is_some_and(|name| name != DEFAULT_WORKSPACE)
    };
    let named = open.tabs.iter().any(named);
    let tabs: Vec<_> = open
        .tabs
        .iter()
        .map(|tab| bmux_start_screen::Tab {
            workspace: tab.workspace.clone().filter(|_| named).unwrap_or_default(),
            name: tab_name(tab),
            later: tab.later,
            picture: tab.picture.clone(),
        })
        .collect();
    let place = open.front().cwd.as_deref().map(|cwd| {
        let inside = shown.home.and_then(|home| cwd.strip_prefix(home).ok());
        match inside {
            Some(inside) if inside.as_os_str().is_empty() => "~".to_owned(),
            Some(inside) => format!("~/{}", inside.display()),
            None => cwd.display().to_string(),
        }
    });
    let used = if open.tabs.iter().any(|tab| tab.clients > 0) {
        "open in another window".to_owned()
    } else {
        open.used().map(|used| ago(used, now)).unwrap_or_default()
    };
    Session {
        id: shown.id,
        name: open.name.clone().unwrap_or_else(|| title(&tabs)),
        place: place.unwrap_or_default(),
        state: shown.state,
        used,
        activity: activity(open),
        tabs,
        moves: shown.moves,
    }
}

/// What `tab` is called: as somebody named it, else after its folder.
fn tab_name(tab: &Tab) -> String {
    // Tabs that nobody named are all called alike.
    let given = tab.name.clone().filter(|name| !is_default(name));
    let folder = || {
        Some(
            tab.cwd
                .as_deref()?
                .file_name()?
                .to_string_lossy()
                .into_owned(),
        )
    };
    let name = given.or_else(folder);
    name.unwrap_or_else(|| "shell".into())
}

/// What a session that nobody named is called: after its workspaces, or, where nobody made
/// any, its tabs, as many as fit in a title, those used last first.
fn title(tabs: &[bmux_start_screen::Tab]) -> String {
    /// Letters of a title.
    const ROOM: usize = 24;
    let mut recent: Vec<_> = tabs.iter().collect();
    recent.sort_by_key(|tab| tab.later);
    let mut names: Vec<&str> = Vec::new();
    for tab in recent {
        let name = if tab.workspace.is_empty() {
            &tab.name
        } else {
            &tab.workspace
        };
        if !names.contains(&name.as_str()) {
            names.push(name);
        }
    }
    let fits = |count: &usize| names[..*count].join(", ").chars().count() <= ROOM;
    let shown = (1..=names.len()).take_while(fits).last().unwrap_or(1);
    let title = names[..shown.min(names.len())].join(", ");
    match names.len().saturating_sub(shown) {
        0 => title,
        more => format!("{title} +{more}"),
    }
}

fn is_default(name: &str) -> bool {
    name.strip_prefix("tab-")
        .is_some_and(|number| number.bytes().all(|digit| digit.is_ascii_digit()))
}

/// More panes that do something make a session livelier.
#[allow(clippy::cast_precision_loss)] // a few panes
fn activity(open: &Open) -> f32 {
    const SHELLS: [&str; 9] = [
        "bash",
        "zsh",
        "fish",
        "nu",
        "sh",
        "dash",
        "pwsh",
        "powershell.exe",
        "cmd.exe",
    ];
    let panes = open.tabs.iter().flat_map(|tab| &tab.picture.panes);
    let busy = panes
        .filter(|pane| !SHELLS.contains(&pane.program.trim_start_matches('-')))
        .count();
    (busy as f32 / 5.0).min(1.0)
}

/// How long ago `used` was, in words.
fn ago(used: u64, now: u64) -> String {
    let minutes = now.saturating_sub(used) / 60_000;
    let (count, unit) = match minutes {
        0 => return "just now".into(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        1440..2880 => return "yesterday".into(),
        2880..86_400 => (minutes / 1440, "day"),
        _ => return "long ago".into(),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_uuid::Uuid;

    fn session(name: Option<&str>, tabs: Vec<Tab>) -> Session {
        let open = Open {
            name: name.map(str::to_owned),
            tabs,
        };
        let shown = Shown {
            id: "1".into(),
            state: SessionState::Running,
            moves: None,
            home: None,
        };
        card(&open, shown, 0)
    }

    fn tab(id: u128, workspace: Option<&str>, name: &str, later: usize) -> Tab {
        Tab {
            id: Uuid::from_u128(id),
            workspace: workspace.map(str::to_owned),
            name: Some(name.into()),
            later,
            cwd: Some("/work/project".into()),
            used: None,
            clients: 0,
            picture: bmux_start_screen::Picture::default(),
        }
    }

    #[test]
    fn a_session_is_one_card_called_after_what_is_in_it() {
        let titles = |tabs| session(None, tabs).name;
        let default = Some(DEFAULT_WORKSPACE);
        let loose = vec![
            tab(1, default, "editor", 1),
            tab(2, default, "tab-2", 0),
            tab(3, default, "a very long name of a tab", 2),
        ];
        assert_eq!(titles(loose), "project, editor +1");
        let workspaces = vec![
            tab(1, default, "editor", 1),
            tab(2, Some("bmux"), "one", 2),
            tab(3, Some("bmux"), "two", 0),
        ];
        assert_eq!(titles(workspaces), "bmux, default");
        let long = "one name that is longer than any title";
        assert_eq!(titles(vec![tab(1, None, long, 0)]), long);
    }

    #[test]
    fn a_name_somebody_gave_a_session_is_its_title() {
        let tabs = vec![tab(1, None, "editor", 0)];
        assert_eq!(session(Some("the big one"), tabs).name, "the big one");
    }

    #[test]
    fn sessions_that_nobody_named_are_called_after_their_folder() {
        let named = |name| session(None, vec![tab(1, None, name, 0)]).name;
        assert_eq!(named("tab-12"), "project");
        assert_eq!(named("tab-less"), "tab-less");
    }

    #[test]
    fn times_are_told_in_words() {
        let minute = 60_000;
        let told = |minutes: u64| ago(0, minutes * minute);
        assert_eq!(told(0), "just now");
        assert_eq!(told(1), "1 minute ago");
        assert_eq!(told(125), "2 hours ago");
        assert_eq!(told(1500), "yesterday");
        assert_eq!(told(3 * 1440), "3 days ago");
        // A clock that was set back.
        assert_eq!(ago(minute, 0), "just now");
    }
}
