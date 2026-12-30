//! Every session a window could open: those on servers that run, whichever build started them,
//! and those that were saved by servers that are gone.
//!
//! Looking changes nothing. No server is started, stopped or asked to do anything but tell.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use bmux_contexts_plugin_api::contexts_state::{self, ContextSummary};
use bmux_error::{Context as _, Result};
use bmux_pane_runtime_plugin_api::{pane_runtime_readiness_v1, pane_runtime_state};
use bmux_sessions_plugin_api::sessions_state;
use bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope;
use bmux_start_screen::{Color, Pane, Picture, Text};
use bmux_tabs_plugin_api::tabs_catalog_v1;
use bmux_workspaces_plugin_api::whole_sessions_state_v1;
use serde::Deserialize;
use switchy_uuid::Uuid;

use crate::runtime_launch::connect_at_paths;
use crate::runtime_paths::RuntimeRoots;
use crate::runtime_selection::ManagedTargetIdentity;

/// How long one server may take to answer: a hung one must not hold up the others' sessions.
const ANSWER: Duration = Duration::from_millis(1500);
/// How many tabs of a session are asked what they show; no more are ever seen at once. Of the
/// others it is only known what runs in them.
const READ: usize = 6;
/// The file in which every build's server saves its layout.
const SAVED: &str = "bmux-managed-snapshots-v1.json";
/// The attribute of a context that says which panes it shows.
pub(crate) const BACKED_BY: &str = "bmux.session_id";
/// A picture's size where nobody said how large the session was.
const USUAL: (u16, u16) = (120, 36);

/// Where a session is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Home {
    /// On a server that runs.
    Running {
        /// Its build and target id; `None` for one that was started without bterm.
        build: Option<(String, String)>,
        roots: RuntimeRoots,
    },
    /// In the layout that a server saved.
    Saved {
        /// Its target id.
        target: String,
        /// Where it runs, if somebody starts it again.
        roots: RuntimeRoots,
    },
}

/// A session one could go to: everything open together, or that was when its server saved it. It
/// has at least one tab. A server can have several.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub home: Home,
    /// What somebody named it.
    pub name: Option<String>,
    /// In their order, those of a workspace together.
    pub tabs: Vec<Tab>,
}

impl Found {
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

/// A server that runs.
#[derive(Debug)]
pub struct Server {
    /// Which build's companion it is; `None` for one that was started without bterm.
    pub identity: Option<ManagedTargetIdentity>,
    /// None where nothing is open.
    pub sessions: Vec<Found>,
}

/// Which workspaces go together on a server, by its own account.
struct Whole {
    name: Option<String>,
    workspaces: Vec<Uuid>,
}

/// The sessions that `tabs`, each with its workspace, belong to. All are one where nobody tells
/// of several: older servers have no others.
fn grouped(home: &Home, wholes: &[Whole], tabs: Vec<(Option<Uuid>, Tab)>) -> Vec<Found> {
    let mut found: Vec<(usize, Found)> = Vec::new();
    for (workspace, tab) in tabs {
        let mut all = wholes.iter();
        let of = workspace.and_then(|id| all.position(|whole| whole.workspaces.contains(&id)));
        let of = of.unwrap_or(0);
        match found.iter_mut().find(|(at, _)| *at == of) {
            Some((_, session)) => session.tabs.push(tab),
            None => found.push((
                of,
                Found {
                    home: home.clone(),
                    name: wholes.get(of).and_then(|whole| whole.name.clone()),
                    tabs: vec![tab],
                },
            )),
        }
    }
    found.into_iter().map(|(_, session)| session).collect()
}

/// The sessions of every running companion of the installation that `roots` belong to, and of
/// the servers with the roots `others`.
///
/// Servers that do not answer in time or are too old to tell are left out: they are no place
/// to send someone. What they saved is found by [`saved`].
pub async fn running(roots: &RuntimeRoots, others: Vec<RuntimeRoots>) -> Vec<Server> {
    let parent = roots.runtime_dir.parent();
    let entries = parent.and_then(|parent| std::fs::read_dir(parent).ok());
    let mut places: Vec<PathBuf> = entries
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        // Not its socket: on Windows that is no file.
        .filter(|place| place.join("server.pid").exists())
        .collect();
    places.sort();
    let companions = places.into_iter().map(|place| RuntimeRoots {
        runtime_dir: place,
        ..roots.clone()
    });
    // Nobody listens where there is no such file.
    let others = others
        .into_iter()
        .filter(|roots| roots.runtime_dir.join("server.pid").exists());
    // A server tells only windows it is attached to how its panes stand, but it saves that.
    // Without it they are shown beside each other.
    let arranged = std::sync::Arc::new(arrangements(roots).unwrap_or_default());
    let mut asked = switchy_async::task::JoinSet::new();
    for roots in companions.chain(others) {
        let arranged = std::sync::Arc::clone(&arranged);
        asked.spawn(async move {
            switchy_async::time::timeout(ANSWER, ask(&roots, &arranged))
                .await
                .ok()?
                .ok()
        });
    }
    let mut found = Vec::new();
    while let Some(answer) = asked.join_next().await {
        found.extend(answer.ok().flatten());
    }
    found.sort_by_key(|server: &Server| {
        let identity = server.identity.as_ref();
        identity.map(|identity| identity.target_id().unwrap_or_default())
    });
    found
}

async fn ask(roots: &RuntimeRoots, arranged: &BTreeMap<Uuid, Arrangement>) -> Result<Server> {
    let mut client = connect_at_paths(&roots.config_paths(), ANSWER).await?;
    let ready = pane_runtime_readiness_v1::client::runtime_readiness(&mut client).await?;
    bmux_error::ensure!(
        ready.execution_ready && !ready.fenced,
        "the server cannot be used"
    );
    let identity = ready.managed_target_identity.as_deref();
    let identity = identity.map(serde_json::from_str).transpose()?;
    bmux_error::ensure!(
        ready.data_dir == roots.data_dir.to_string_lossy()
            && ready.state_dir == roots.state_dir.to_string_lossy(),
        "the server belongs to another installation"
    );
    let build = |identity: &ManagedTargetIdentity| {
        Ok::<_, bmux_error::Error>((identity.artifact_set_sha256.clone(), identity.target_id()?))
    };
    let build = identity.as_ref().map(build).transpose()?;
    // Those used last come first.
    let contexts = contexts_state::client::list_contexts(&mut client).await?;
    // Every tab in its order. An older server may not tell; it has them all the same.
    let places = tabs_catalog_v1::client::list_tabs(&mut client).await;
    let places = places.ok().and_then(Result::ok).unwrap_or_default();
    let wholes = whole_sessions_state_v1::client::list_sessions(&mut client).await;
    let wholes = wholes.ok().and_then(Result::ok).unwrap_or_default();
    let wholes = wholes.into_iter().map(|whole| Whole {
        name: whole.name,
        workspaces: whole.workspace_ids,
    });
    let wholes: Vec<_> = wholes.collect();
    let mut tabs = Vec::new();
    for session in sessions_state::client::list_sessions(&mut client).await? {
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
        let listed = pane_runtime_state::client::list_panes(&mut client, Some(session.id)).await?;
        let panes = listed.map(|listed| listed.panes).unwrap_or_default();
        let focused = panes.iter().find(|pane| pane.focused).or(panes.first());
        let cwd = focused.and_then(|pane| pane.cwd.clone());
        let mut shown = Vec::new();
        for pane in &panes {
            let text = if later < READ {
                pane_runtime_state::client::pane_screen_text(&mut client, session.id, pane.id)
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
    let home = Home::Running {
        build,
        roots: roots.clone(),
    };
    let tabs = tabs.into_iter().map(|(place, tab)| {
        let place = places.get(place);
        (place.map(|place| place.workspace_id), tab)
    });
    Ok(Server {
        identity,
        sessions: grouped(&home, &wholes, tabs.collect()),
    })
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
struct Arrangement {
    columns: u16,
    rows: u16,
    panes: Vec<(Uuid, [u16; 4])>,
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
fn program_name(command: &str) -> String {
    let first = command.split_whitespace().next().unwrap_or(command);
    let name = Path::new(first).file_name();
    name.map_or_else(
        || first.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[derive(Deserialize)]
struct Catalog {
    version: u32,
    targets: BTreeMap<String, Entry>,
}

#[derive(Deserialize)]
struct Entry {
    identity: ManagedTargetIdentity,
    envelope: CombinedSnapshotEnvelope,
}

/// What is read here of the parts of a layout. Other builds wrote them, so everything that a
/// session can be shown without is optional, and what is new to this build is passed over.
#[derive(Deserialize)]
struct Panes {
    sessions: Vec<SavedSession>,
}

#[derive(Deserialize)]
struct SavedSession {
    session_id: Uuid,
    panes: Vec<SavedPane>,
    focused_pane_id: Option<Uuid>,
    layout_root: Option<Layout>,
    attach_viewport: Option<Viewport>,
}

#[derive(Deserialize)]
struct SavedPane {
    id: Uuid,
    shell: String,
    active_command: Option<String>,
    last_known_cwd: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Layout {
    Leaf {
        pane_id: Uuid,
    },
    Split {
        direction: Direction,
        ratio: f32,
        first: Box<Self>,
        second: Box<Self>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Direction {
    /// Beside each other.
    Vertical,
    /// Above each other.
    Horizontal,
}

#[derive(Deserialize)]
struct Viewport {
    cols: u16,
    rows: u16,
}

#[derive(Deserialize)]
struct Named {
    id: Uuid,
    name: Option<String>,
}

#[derive(Deserialize)]
struct Workspace {
    id: Uuid,
    name: Option<String>,
    /// The session it belongs to; none is the main one.
    session: Option<Named>,
}

/// The tabs and which was used last.
#[derive(Deserialize, Default)]
struct Contexts {
    contexts: BTreeMap<Uuid, Context>,
    session_by_context: BTreeMap<Uuid, Uuid>,
    mru_contexts: Vec<Uuid>,
}

#[derive(Deserialize)]
struct Context {
    name: Option<String>,
}

/// The tabs of each workspace in their order.
#[derive(Deserialize, Default)]
struct Orders {
    orders: BTreeMap<Uuid, Vec<Uuid>>,
}

#[derive(Deserialize, Default)]
struct Views {
    documents: Vec<Document>,
}

#[derive(Deserialize)]
struct Document {
    #[serde(default)]
    outcomes: Vec<Outcome>,
}

#[derive(Deserialize)]
struct Outcome {
    recorded_at_ms: u64,
}

/// What every server of the installation saved, by its target id.
fn catalog(roots: &RuntimeRoots) -> Result<BTreeMap<String, Entry>> {
    let path = roots.data_dir.join("runtime").join(SAVED);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let catalog: Catalog =
        serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))?;
    bmux_error::ensure!(
        catalog.version == 1,
        "{} is of a newer version",
        path.display()
    );
    Ok(catalog.targets)
}

/// How the panes of every saved session stand.
fn arrangements(roots: &RuntimeRoots) -> Result<BTreeMap<Uuid, Arrangement>> {
    let entries = catalog(roots)?.into_values();
    let sessions = entries.filter_map(|entry| panes(&entry.envelope));
    Ok(sessions
        .flat_map(|panes| panes.sessions)
        .map(|session| (session.session_id, arrangement(&session)))
        .collect())
}

/// The part of a layout that says what is in it and where.
fn panes(envelope: &CombinedSnapshotEnvelope) -> Option<Panes> {
    envelope.validate().ok()?;
    let mut sections = envelope.sections.iter();
    let section = sections.find(|section| section.id == "bmux.pane_runtime/pane-runtime")?;
    serde_json::from_slice(&section.bytes).ok()
}

/// The sessions that servers with the configuration sources `scope_id` saved, but for those
/// whose target is in `live`: their sessions still run.
///
/// # Errors
/// The file of saved layouts is there and cannot be read. A single layout that cannot be
/// understood is only left out.
pub fn saved(roots: &RuntimeRoots, scope_id: &str, live: &BTreeSet<String>) -> Result<Vec<Found>> {
    let mut found = Vec::new();
    for (target, entry) in catalog(roots)? {
        if entry.identity.scope_id != scope_id || live.contains(&target) {
            continue;
        }
        let roots = entry.identity.durable_roots.for_target(&target)?;
        let home = Home::Saved { target, roots };
        found.extend(layout(&entry.envelope, &home).unwrap_or_default());
    }
    // The one used last comes first.
    found.sort_by_key(|found| std::cmp::Reverse(found.used()));
    // What was brought back by another build is saved by both.
    let mut seen = BTreeSet::new();
    without(&mut found, |tab| !seen.insert(tab));
    Ok(found)
}

/// Leave out the tabs that are `elsewhere`, and sessions that have no others.
pub fn without(found: &mut Vec<Found>, mut elsewhere: impl FnMut(Uuid) -> bool) {
    for session in found.iter_mut() {
        session.tabs.retain(|tab| !elsewhere(tab.id));
    }
    found.retain(|session| !session.tabs.is_empty());
}

fn layout(envelope: &CombinedSnapshotEnvelope, home: &Home) -> Option<Vec<Found>> {
    let panes = panes(envelope)?;
    let names: Vec<Named> = part(envelope, "bmux.sessions/session-manager");
    let contexts: Contexts = part(envelope, "bmux.contexts/context-state");
    let workspaces: Vec<Workspace> = part(envelope, "bmux.workspaces/catalog");
    let Orders { orders } = part(envelope, "bmux.tabs/arrangements");
    // Nothing says when a layout was saved, but the tabs' changes are dated.
    let views: Views = part(envelope, "bmux.tabs/personal-views");
    let changes = views
        .documents
        .iter()
        .flat_map(|document| &document.outcomes);
    let used = changes.map(|change| change.recorded_at_ms).max();
    let mut tabs = Vec::new();
    for session in panes.sessions {
        if session.panes.is_empty() {
            continue;
        }
        let mut backed = contexts.session_by_context.iter();
        let context = backed.find(|(_, of)| **of == session.session_id);
        let context = context.map(|(context, _)| *context);
        let mut all = workspaces.iter().enumerate();
        let place = all.find_map(|(at, workspace)| {
            let mut tabs = orders.get(&workspace.id)?.iter();
            Some((at, tabs.position(|tab| Some(*tab) == context)?))
        });
        let mut recent = contexts.mru_contexts.iter();
        let later = recent.position(|tab| Some(*tab) == context);
        let given = context.and_then(|context| contexts.contexts.get(&context)?.name.clone());
        let mut focused = session.panes.iter();
        let focused = focused.find(|pane| Some(pane.id) == session.focused_pane_id);
        let focused = focused.or(session.panes.first());
        let tab = Tab {
            id: session.session_id,
            workspace: place.and_then(|(at, _)| workspaces[at].name.clone()),
            name: given.or_else(|| {
                let named = names.iter().find(|named| named.id == session.session_id);
                named?.name.clone()
            }),
            later: later.unwrap_or(contexts.mru_contexts.len()),
            cwd: focused
                .and_then(|pane| pane.last_known_cwd.clone())
                .map(PathBuf::from),
            used,
            clients: 0,
            picture: arranged(&session),
        };
        // What has no place comes last.
        tabs.push((place.unwrap_or((usize::MAX, usize::MAX)), tab));
    }
    tabs.sort_by_key(|(place, _)| *place);
    let tabs = tabs.into_iter().map(|((workspace, _), tab)| {
        let workspace = workspaces.get(workspace);
        (workspace.map(|workspace| workspace.id), tab)
    });
    Some(grouped(home, &wholes(&workspaces), tabs.collect()))
}

/// The sessions of saved workspaces.
fn wholes(workspaces: &[Workspace]) -> Vec<Whole> {
    let of = |workspace: &Workspace| {
        let session = workspace.session.as_ref();
        session.map_or_else(Uuid::nil, |session| session.id)
    };
    let mut ids: Vec<Uuid> = Vec::new();
    let mut wholes: Vec<Whole> = Vec::new();
    for workspace in workspaces {
        let id = of(workspace);
        if let Some(at) = ids.iter().position(|known| *known == id) {
            wholes[at].workspaces.push(workspace.id);
        } else {
            ids.push(id);
            wholes.push(Whole {
                name: workspace
                    .session
                    .as_ref()
                    .and_then(|session| session.name.clone()),
                workspaces: vec![workspace.id],
            });
        }
    }
    wholes
}

/// One plugin's part of a layout, empty where it is missing or cannot be understood.
fn part<T: Default + serde::de::DeserializeOwned>(
    envelope: &CombinedSnapshotEnvelope,
    id: &str,
) -> T {
    let mut sections = envelope.sections.iter();
    let section = sections.find(|section| section.id == id);
    section
        .and_then(|section| serde_json::from_slice(&section.bytes).ok())
        .unwrap_or_default()
}

/// The panes of a saved session where they were.
fn arranged(session: &SavedSession) -> Picture {
    let Arrangement {
        columns,
        rows,
        panes,
    } = arrangement(session);
    let shown = panes.into_iter().map(|(id, [column, row, columns, rows])| {
        let pane = session.panes.iter().find(|pane| pane.id == id);
        let program = pane.map(|pane| {
            let command = pane.active_command.as_deref();
            program_name(command.unwrap_or(&pane.shell))
        });
        Pane {
            column,
            row,
            columns,
            rows,
            program: program.unwrap_or_default(),
            text: Vec::new(),
            cursor: None,
        }
    });
    Picture {
        columns,
        rows,
        panes: shown.collect(),
    }
}

fn arrangement(session: &SavedSession) -> Arrangement {
    let size = session.attach_viewport.as_ref();
    let (columns, rows) = size
        .map(|size| (size.cols, size.rows))
        .filter(|(columns, rows)| *columns > 1 && *rows > 1)
        .unwrap_or(USUAL);
    let mut panes = Vec::new();
    if let Some(root) = &session.layout_root {
        place(root, [0, 0, columns, rows], &mut panes);
    }
    Arrangement {
        columns,
        rows,
        panes,
    }
}

fn place(node: &Layout, area: [u16; 4], placed: &mut Vec<(Uuid, [u16; 4])>) {
    let [column, row, columns, rows] = area;
    match node {
        Layout::Leaf { pane_id } => placed.push((*pane_id, area)),
        Layout::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            // The parts stay within the whole, whatever was written.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // a part of a u16
            let part = |whole: u16| (f32::from(whole) * ratio.clamp(0.0, 1.0)).round() as u16;
            let (one, other) = match direction {
                Direction::Vertical => {
                    let at = part(columns);
                    (
                        [column, row, at, rows],
                        [column + at, row, columns - at, rows],
                    )
                }
                Direction::Horizontal => {
                    let at = part(rows);
                    (
                        [column, row, columns, at],
                        [column, row + at, columns, rows - at],
                    )
                }
            };
            place(first, one, placed);
            place(second, other, placed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_snapshot_plugin_api::envelope::SectionV1;
    use serde_json::{Value, json};

    const SCOPE: &str = "scope";

    fn section(id: &str, value: &Value) -> SectionV1 {
        SectionV1 {
            id: id.into(),
            version: 1,
            bytes: serde_json::to_vec(value).unwrap(),
        }
    }

    fn id(at: u128) -> Uuid {
        Uuid::from_u128(at)
    }

    #[test]
    fn a_server_has_as_many_sessions_as_its_workspaces_belong_to() {
        let home = Home::Saved {
            target: "a".into(),
            roots: RuntimeRoots::from_root(std::env::temp_dir().join("bterm-wholes")).unwrap(),
        };
        let tab = |at: u128, workspace: u128| {
            let tab = Tab {
                id: id(at),
                workspace: None,
                name: None,
                later: 0,
                cwd: None,
                used: None,
                clients: 0,
                picture: Picture::default(),
            };
            (Some(id(workspace)), tab)
        };
        let side = json!({"id": id(9), "name": "side"});
        let workspaces: Vec<Workspace> = serde_json::from_value(json!([
            {"id": id(0), "name": "default"},
            {"id": id(1), "name": "side", "session": side},
            {"id": id(2), "name": "mail"},
            {"id": id(3), "name": "tests", "session": side},
        ]))
        .unwrap();
        let tabs = vec![tab(10, 0), tab(11, 1), tab(12, 2), tab(13, 3)];
        let told = |wholes: &[Whole]| -> Vec<(Option<String>, Vec<u128>)> {
            grouped(&home, wholes, tabs.clone())
                .into_iter()
                .map(|found| {
                    let tabs = found.tabs.iter().map(|tab| tab.id.as_u128());
                    (found.name.clone(), tabs.collect())
                })
                .collect()
        };
        assert_eq!(
            told(&wholes(&workspaces)),
            [(None, vec![10, 12]), (Some("side".into()), vec![11, 13])]
        );
        // An older server tells of none: all is one.
        assert_eq!(told(&[]), [(None, vec![10, 11, 12, 13])]);
    }

    /// The target `name`, as an id is written.
    fn id_of(name: &str) -> String {
        name.bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            + &"0".repeat(64 - 2 * name.len())
    }

    fn entry(roots: &RuntimeRoots, scope: &str, name: &str, used: u64) -> Value {
        // One session of its own.
        let session = id(u128::from(used));
        let identity = ManagedTargetIdentity {
            schema_version: 1,
            compatibility_id: "some build".into(),
            artifact_set_sha256: "a".into(),
            companion_sha256: "b".into(),
            configuration_id: "c".into(),
            scope_id: scope.into(),
            durable_roots: roots.clone(),
        };
        let pane = |at: u128, command: Option<&str>| {
            json!({"id": id(at), "shell": "/bin/zsh", "active_command": command,
                   "last_known_cwd": format!("/work/{at}"), "from_a_newer_build": true})
        };
        let leaf = |at: u128| json!({"kind": "leaf", "pane_id": id(at)});
        let panes = json!({"sessions": [{
            "session_id": session,
            "panes": [pane(2, Some("nvim src/main.rs")), pane(3, None), pane(4, None)],
            "focused_pane_id": id(3),
            "layout_root": {"kind": "split", "direction": "vertical", "ratio": 0.6,
                "first": leaf(2),
                "second": {"kind": "split", "direction": "horizontal", "ratio": 0.5,
                    "first": leaf(3), "second": leaf(4)}},
            "attach_viewport": {"cols": 100, "rows": 40},
        }]});
        let envelope = CombinedSnapshotEnvelope::build(vec![
            section("bmux.pane_runtime/pane-runtime", &panes),
            section(
                "bmux.sessions/session-manager",
                &json!([{"id": session, "name": name}]),
            ),
            section(
                "bmux.tabs/personal-views",
                &json!({"documents": [{"outcomes": [{"recorded_at_ms": used}, {"recorded_at_ms": 1}]}]}),
            ),
        ])
        .unwrap();
        json!({"identity": identity, "envelope": envelope})
    }

    fn write(root: &Path, targets: &Value) -> RuntimeRoots {
        let roots = RuntimeRoots::from_root(root.to_path_buf()).unwrap();
        let directory = roots.data_dir.join("runtime");
        std::fs::create_dir_all(&directory).unwrap();
        let catalog = json!({"version": 1, "targets": targets});
        std::fs::write(directory.join(SAVED), catalog.to_string()).unwrap();
        roots
    }

    #[test]
    fn sessions_of_other_builds_are_found_with_the_newest_first_and_as_they_were() {
        let root = bmux_test_tmp::FixtureDir::create("bterm-sessions-arranged").unwrap();
        let roots = RuntimeRoots::from_root(root.path().to_path_buf()).unwrap();
        let roots = write(
            root.path(),
            &json!({
                id_of("one"): entry(&roots, SCOPE, "older", 10),
                id_of("two"): entry(&roots, SCOPE, "newer", 20),
                id_of("elsewhere"): entry(&roots, "another configuration", "foreign", 30),
                id_of("running"): entry(&roots, SCOPE, "still there", 40),
            }),
        );
        let live = BTreeSet::from([id_of("running")]);
        let found = saved(&roots, SCOPE, &live).unwrap();
        let names: Vec<_> = found
            .iter()
            .filter_map(|found| found.front().name.as_deref())
            .collect();
        assert_eq!(names, ["newer", "older"]);
        assert!(matches!(&found[0].home, Home::Saved { target, .. } if *target == id_of("two")));
        let newest = found[0].front();
        assert_eq!(newest.cwd.as_deref(), Some(Path::new("/work/3")));
        let panes = newest.picture.panes.iter();
        let areas: Vec<_> = panes
            .map(|pane| {
                (
                    pane.program.as_str(),
                    pane.column,
                    pane.row,
                    pane.columns,
                    pane.rows,
                )
            })
            .collect();
        assert_eq!(
            areas,
            [
                ("nvim", 0, 0, 60, 40),
                ("zsh", 60, 0, 40, 20),
                ("zsh", 60, 20, 40, 20)
            ]
        );
    }

    #[test]
    fn a_damaged_layout_hides_only_itself() {
        let root = bmux_test_tmp::FixtureDir::create("bterm-sessions-damaged").unwrap();
        let roots = RuntimeRoots::from_root(root.path().to_path_buf()).unwrap();
        let mut damaged = entry(&roots, SCOPE, "damaged", 50);
        damaged["envelope"]["checksum"] = json!(1);
        let good = entry(&roots, SCOPE, "good", 10);
        let roots = write(root.path(), &json!({id_of("a"): damaged, id_of("b"): good}));
        let found = saved(&roots, SCOPE, &BTreeSet::new()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].front().name.as_deref(), Some("good"));
    }

    #[test]
    fn a_session_is_all_the_tabs_of_all_workspaces_in_their_order() {
        let pane = |at: u128| {
            json!({"session_id": id(at), "focused_pane_id": null, "layout_root": null,
                "attach_viewport": null,
                "panes": [{"id": id(at + 100), "shell": "zsh"}]})
        };
        // Tab n shows what n + 10 runs.
        let named = |at: u128, name: &str| (id(at).to_string(), json!({"name": name}));
        let contexts = BTreeMap::from([named(1, "tests"), named(2, "editor"), named(3, "site")]);
        let envelope = CombinedSnapshotEnvelope::build(vec![
            section(
                "bmux.pane_runtime/pane-runtime",
                &json!({"sessions": [pane(11), pane(12), pane(13), pane(14)]}),
            ),
            section(
                "bmux.contexts/context-state",
                &json!({"contexts": contexts,
                    "session_by_context": {id(1).to_string(): id(11),
                        id(2).to_string(): id(12), id(3).to_string(): id(13)},
                    "mru_contexts": [id(3), id(1), id(2)]}),
            ),
            section(
                "bmux.workspaces/catalog",
                &json!([{"id": id(8), "name": "bmux"}, {"id": id(7), "name": "web"}]),
            ),
            section(
                "bmux.tabs/arrangements",
                &json!({"orders": {id(8).to_string(): [id(2), id(1)], id(7).to_string(): [id(3)]}}),
            ),
        ])
        .unwrap();
        let sessions = layout(
            &envelope,
            &Home::Saved {
                target: "a".into(),
                roots: RuntimeRoots::from_root(std::env::temp_dir().join("bterm-order")).unwrap(),
            },
        )
        .unwrap();
        assert_eq!(sessions.len(), 1);
        let told: Vec<_> = sessions[0]
            .tabs
            .iter()
            .map(|tab| (tab.workspace.as_deref(), tab.name.as_deref(), tab.later))
            .collect();
        assert_eq!(
            told,
            [
                (Some("bmux"), Some("editor"), 2),
                (Some("bmux"), Some("tests"), 1),
                (Some("web"), Some("site"), 0),
                (None, None, 3),
            ]
        );
    }

    #[test]
    fn nothing_saved_yet_is_no_error() {
        let root = bmux_test_tmp::FixtureDir::create("bterm-sessions-none").unwrap();
        let roots = RuntimeRoots::from_root(root.path().to_path_buf()).unwrap();
        assert!(saved(&roots, SCOPE, &BTreeSet::new()).unwrap().is_empty());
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
