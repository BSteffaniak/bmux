//! What is open on a bmux server, as somebody sees it who chooses where to go on: whole
//! sessions, their tabs and what these show; and what the start screen remembers of it.
//!
//! Looking changes nothing: a server is only asked to tell.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

mod memory;
mod words;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bmux_client::BmuxClient;
use bmux_contexts_plugin_api::contexts_state::{self, ContextSummary};
use bmux_error::{Context as _, Result};
use bmux_pane_runtime_plugin_api::pane_runtime_state;
use bmux_sessions_plugin_api::sessions_state;
use bmux_start_screen::{Color, Pane, Picture, Text};
use bmux_tabs_plugin_api::tabs_catalog_v1;
use bmux_workspaces_plugin_api::{whole_sessions_commands_v1, whole_sessions_state_v1};
use switchy_uuid::Uuid;

pub use bmux_config::OnLaunch;
pub use memory::{StartMemory, always};
pub use words::{Shown as Telling, card};

/// How many tabs of a server are asked what they show; no more are ever seen at once. Of the
/// others it is only known what runs in them.
const READ: usize = 6;
/// The attribute of a tab that says what runs in it.
const BACKED_BY: &str = "bmux.session_id";
/// A picture's size where nobody said how large the session was.
pub const USUAL: (u16, u16) = (120, 36);

/// A session one could go to: everything open together, or that was when its server saved it. It
/// has at least one tab. A server can have several.
#[derive(Debug, Clone, PartialEq)]
pub struct Open {
    /// What somebody named it.
    pub name: Option<String>,
    /// In their order, those of a workspace together.
    pub tabs: Vec<Tab>,
}

impl Open {
    /// The tab used last, where one goes on.
    ///
    /// # Panics
    /// There is no tab, which nobody finds.
    #[must_use]
    pub fn front(&self) -> &Tab {
        let front = self.tabs.iter().min_by_key(|tab| tab.later);
        front.expect("a session has a tab")
    }

    #[must_use]
    pub fn has(&self, tab: Uuid) -> bool {
        self.tabs.iter().any(|known| known.id == tab)
    }

    /// When any of it was used last, in milliseconds of the epoch, if that was noted.
    #[must_use]
    pub fn used(&self) -> Option<u64> {
        self.tabs.iter().filter_map(|tab| tab.used).max()
    }
}

/// A tab of a session, by the id of what runs in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Tab {
    pub id: Uuid,
    pub workspace: Option<String>,
    pub name: Option<String>,
    /// How many tabs were used after it.
    pub later: usize,
    /// Where its focused pane is, or its first one.
    pub cwd: Option<PathBuf>,
    /// When it was used last, in milliseconds of the epoch, if that was noted.
    pub used: Option<u64>,
    /// How many windows show it now.
    pub clients: u32,
    pub picture: Picture,
}

/// Which workspaces go together on a server, by its own account.
pub struct Whole {
    pub name: Option<String>,
    pub workspaces: Vec<Uuid>,
}

/// The sessions that `tabs`, each with its workspace, belong to. All are one where nobody tells
/// of several: older servers have no others.
#[must_use]
pub fn grouped(wholes: &[Whole], tabs: Vec<(Option<Uuid>, Tab)>) -> Vec<Open> {
    let mut found: Vec<(usize, Open)> = Vec::new();
    for (workspace, tab) in tabs {
        let mut all = wholes.iter();
        let of = workspace.and_then(|id| all.position(|whole| whole.workspaces.contains(&id)));
        let of = of.unwrap_or(0);
        match found.iter_mut().find(|(at, _)| *at == of) {
            Some((_, session)) => session.tabs.push(tab),
            None => found.push((
                of,
                Open {
                    name: wholes.get(of).and_then(|whole| whole.name.clone()),
                    tabs: vec![tab],
                },
            )),
        }
    }
    found.into_iter().map(|(_, session)| session).collect()
}

/// Everything open on the server of `client`, whole sessions with their tabs. `arranged` says how
/// the panes of some tabs stand; without it they are shown beside each other.
///
/// # Errors
/// The server does not answer.
pub async fn tell(
    client: &mut BmuxClient,
    arranged: &BTreeMap<Uuid, Arrangement>,
) -> Result<Vec<Open>> {
    // Those used last come first.
    let contexts = contexts_state::client::list_contexts(client).await?;
    // Every tab in its order. An older server may not tell; it has them all the same.
    let places = tabs_catalog_v1::client::list_tabs(client).await;
    let places = places.ok().and_then(Result::ok).unwrap_or_default();
    let wholes = whole_sessions_state_v1::client::list_sessions(client).await;
    let wholes = wholes.ok().and_then(Result::ok).unwrap_or_default();
    let wholes = wholes.into_iter().map(|whole| Whole {
        name: whole.name,
        workspaces: whole.workspace_ids,
    });
    let wholes: Vec<_> = wholes.collect();
    let mut tabs = Vec::new();
    for session in sessions_state::client::list_sessions(client).await? {
        let holds = |context: &ContextSummary| {
            context.attributes.get(BACKED_BY) == Some(&session.id.to_string())
        };
        let later = contexts.iter().position(holds);
        let context = later.map(|at| &contexts[at]);
        let place = context.and_then(|context| {
            let id = context.id.to_string();
            places.iter().position(|place| place.id == id)
        });
        let later = later.unwrap_or(contexts.len());
        let listed = pane_runtime_state::client::list_panes(client, Some(session.id)).await?;
        let panes = listed.map(|listed| listed.panes).unwrap_or_default();
        let focused = panes.iter().find(|pane| pane.focused).or(panes.first());
        let cwd = focused.and_then(|pane| pane.cwd.clone());
        let mut shown = Vec::new();
        for pane in &panes {
            let text = if later < READ {
                pane_runtime_state::client::pane_screen_text(client, session.id, pane.id)
                    .await?
                    .map(|screen| screen.text)
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let program = pane.active_command.as_deref().unwrap_or(&pane.shell);
            shown.push(Shown {
                id: pane.id,
                program: program_name(program),
                text,
            });
        }
        let tab = Tab {
            id: session.id,
            workspace: place.map(|at| places[at].workspace.clone()),
            name: context
                .and_then(|context| context.name.clone())
                .or(session.name),
            later,
            cwd: cwd.map(PathBuf::from),
            used: None,
            clients: session.client_count,
            picture: arranged
                .get(&session.id)
                .and_then(|arranged| arranged.picture(&shown))
                .unwrap_or_else(|| beside(&shown)),
        };
        // What has no place comes last.
        tabs.push((place.unwrap_or(usize::MAX), tab));
    }
    tabs.sort_by_key(|(place, _)| *place);
    let tabs = tabs.into_iter().map(|(place, tab)| {
        let place = places.get(place);
        (place.map(|place| place.workspace_id), tab)
    });
    Ok(grouped(&wholes, tabs.collect()))
}

/// A session with nothing in it yet, beside those the server has: what runs in its tab.
///
/// # Errors
/// The server does not make one.
pub async fn fresh(client: &mut BmuxClient) -> Result<Uuid> {
    let made = whole_sessions_commands_v1::client::new_session(client, None)
        .await?
        .map_err(|error| bmux_error::err!("create a session: {error:?}"))?;
    let tab = made.selected_context_id.context("it has no tab")?;
    let tabs = contexts_state::client::list_contexts(client).await?;
    let tab = tabs.iter().find(|known| known.id == tab);
    let shows = tab.and_then(|tab| tab.attributes.get(BACKED_BY));
    shows
        .and_then(|id| Uuid::parse_str(id).ok())
        .context("the new session has no id")
}

/// A pane of a session that runs.
struct Shown {
    id: Uuid,
    program: String,
    text: String,
}

impl Shown {
    fn pane(&self, [column, row, columns, rows]: [u16; 4]) -> Pane {
        Pane {
            column,
            row,
            columns,
            rows,
            program: self.program.clone(),
            text: lines(&self.text, columns, rows),
            cursor: None,
        }
    }
}

/// Where a session's panes stand: column, row, columns and rows of each.
pub struct Arrangement {
    pub columns: u16,
    pub rows: u16,
    pub panes: Vec<(Uuid, [u16; 4])>,
}

impl Arrangement {
    /// The session with what is in its panes now, unless it has others than when this was saved.
    fn picture(&self, shown: &[Shown]) -> Option<Picture> {
        let same = self.panes.len() == shown.len();
        let place = |shown: &Shown| {
            let mut panes = self.panes.iter();
            Some(shown.pane(panes.find(|(id, _)| *id == shown.id)?.1))
        };
        let panes: Option<Vec<_>> = shown.iter().map(place).collect();
        Some(Picture {
            columns: self.columns,
            rows: self.rows,
            panes: panes.filter(|_| same)?,
        })
    }
}

/// Panes whose arrangement is not known, side by side in rows of at most three.
fn beside(panes: &[Shown]) -> Picture {
    let (columns, rows) = USUAL;
    let across = u16::try_from(panes.len().clamp(1, 3)).unwrap_or(1);
    let down = u16::try_from(panes.len().div_ceil(3).max(1)).unwrap_or(1);
    let (width, height) = (columns / across, (rows / down).max(1));
    let shown = (0_u16..)
        .zip(panes)
        .map(|(at, pane)| pane.pane([at % across * width, at / across * height, width, height]));
    Picture {
        columns,
        rows,
        panes: shown.collect(),
    }
}

/// The last lines of `text` that fit, as a shell shows them.
fn lines(text: &str, columns: u16, rows: u16) -> Vec<Text> {
    let all: Vec<&str> = text.trim_end().lines().collect();
    let room = usize::from(rows.saturating_sub(1));
    let kept = &all[all.len().saturating_sub(room)..];
    let wide = usize::from(columns.saturating_sub(2));
    let shown = (0_u16..)
        .zip(kept)
        .filter(|(_, line)| !line.trim().is_empty());
    shown
        .map(|(row, line)| Text {
            column: 1,
            row,
            text: line.chars().take(wide).collect(),
            color: Color(201, 209, 217),
        })
        .collect()
}

/// `command` without where it is and what it was given.
#[must_use]
pub fn program_name(command: &str) -> String {
    let first = command.split_whitespace().next().unwrap_or(command);
    let name = Path::new(first).file_name();
    name.map_or_else(
        || first.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(at: u128) -> Uuid {
        Uuid::from_u128(at)
    }

    #[test]
    fn panes_that_run_stand_where_they_were_saved_unless_there_are_others_now() {
        let shown = |at: u128| Shown {
            id: id(at),
            program: "nvim".into(),
            text: "text".into(),
        };
        let saved = Arrangement {
            columns: 100,
            rows: 40,
            panes: vec![(id(1), [0, 0, 30, 40]), (id(2), [30, 0, 70, 40])],
        };
        let picture = saved.picture(&[shown(2), shown(1)]).unwrap();
        assert_eq!((picture.columns, picture.rows), (100, 40));
        assert_eq!(
            (picture.panes[0].column, picture.panes[0].columns),
            (30, 70)
        );
        assert!(saved.picture(&[shown(1)]).is_none());
        assert!(saved.picture(&[shown(1), shown(3)]).is_none());
    }

    #[test]
    fn long_output_shows_its_end() {
        let text = lines("one\ntwo\n\nthree and more\n\n", 7, 4);
        let shown: Vec<_> = text
            .iter()
            .map(|text| (text.row, text.text.as_str()))
            .collect();
        assert_eq!(shown, [(0, "two"), (2, "three")]);
    }
}
