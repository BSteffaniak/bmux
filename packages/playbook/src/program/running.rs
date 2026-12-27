//! The programs of a playbook run, and the steps that concern them.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use bmux_attach_layout_protocol::{PaneState, PaneSummary};
use bmux_client::ClientError;
use bmux_error::{Context as _, Result, bail, ensure};
use bmux_ipc::{ErrorCode, IpcEndpoint};
use bmux_pane_runtime_plugin_api::pane_runtime_state;
use bmux_pane_runtime_plugin_client::BmuxPaneRuntimeClientExt as _;
use bmux_sessions_plugin_api::sessions_state;
use bmux_tabs_plugin_api::tabs_commands;
use switchy_async::io::AsyncReadExt as _;
use switchy_uuid::Uuid;

use super::actor::{Change, Program, signal_description};
use super::machine::Machine;
use super::relay::PROGRAM_MODE;
use super::step::{ProgramSource, ProgramState, ProgramStep, StartProgram};
use super::wire::FromPane;
use super::{builtin, input, script};
use crate::rt::{PrivateListener, PrivateStream};
use crate::screen::ScreenInspector;
use crate::subst::RuntimeVars;
use crate::terminal_input::terminal_grid_rows_to_text;
use crate::transport::ExecutionClient;
use crate::types::{SplitDirection, StepFailure};

/// How often a pane is looked at that must change by itself. No result depends
/// on it.
const POLL: Duration = Duration::from_millis(10);
/// A check that waits gives up so long before the playbook's own timeout, to
/// say what it waited for.
const REPORT_TIME: Duration = Duration::from_millis(250);
/// A server that does not know by then that a process ended never will.
const END_BOUND: Duration = Duration::from_secs(30);
/// How much of what a program wrote is read when it did not start.
const LAST_WORDS_BYTES: usize = 16 * 1024;

struct Running {
    program: Program,
    session_id: Uuid,
    real_time: bool,
    gone: bool,
}

/// What became of a pane that takes no input, or whose program is gone.
enum Fate {
    /// The server knows how its process ended.
    Ended,
    Closed,
    /// It is open, but not shown: another pane is zoomed.
    Hidden,
}

/// The programs started so far whose panes are open, by pane.
#[derive(Default)]
pub struct Programs {
    running: BTreeMap<Uuid, Running>,
    last_marker: u64,
    /// The files that `@resource` names; none where nothing can name one.
    pub resources: Option<BTreeMap<String, PathBuf>>,
}

impl Programs {
    pub const fn new() -> Self {
        Self {
            running: BTreeMap::new(),
            last_marker: 0,
            resources: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.running.is_empty()
    }

    /// Whether this pane changes only when the playbook makes it, and is done
    /// with everything it made it do.
    pub fn is_settled(&self, pane_id: Uuid) -> bool {
        self.running
            .get(&pane_id)
            .is_some_and(|running| running.gone || !running.real_time)
    }

    /// Read a file that `@resource` names.
    pub fn read_resource(&self, name: &str) -> Result<String> {
        let path = self
            .resources
            .as_ref()
            .context(
                "interactive mode has no @resource files; run a playbook file to use its own programs and screen files",
            )?
            .get(name)
            .with_context(|| format!("no @resource is named '{name}'"))?;
        std::fs::read_to_string(path).with_context(|| format!("failed reading resource '{name}'"))
    }
}

async fn panes(client: &mut ExecutionClient, session_id: Uuid) -> Result<Vec<PaneSummary>> {
    Ok(client
        .attach_layout(session_id)
        .await
        .map_err(|error| bmux_error::err!("layout failed: {error}"))?
        .panes)
}

fn target(panes: &[PaneSummary], index: Option<u32>) -> Result<&PaneSummary> {
    panes
        .iter()
        .find(|pane| index.map_or(pane.focused, |index| pane.index == index))
        .with_context(|| {
            index.map_or_else(
                || "no focused pane".to_owned(),
                |index| format!("pane index {index} not found"),
            )
        })
}

/// Run one of the program steps.
pub async fn execute(
    step: &ProgramStep,
    client: &mut ExecutionClient,
    inspector: &mut ScreenInspector,
    session_id: Uuid,
    runtime_vars: &mut RuntimeVars,
    deadline: Instant,
) -> Result<Option<String>> {
    let programs = &mut inspector.programs;
    if let ProgramStep::Start(start) = step {
        return begin(start, client, programs, session_id, runtime_vars, deadline).await;
    }
    let panes = panes(client, session_id).await?;
    let pane = target(&panes, step.pane())?;
    let running = programs
        .running
        .get(&pane.id)
        .with_context(|| format!("pane {} runs no program of start-program", pane.index))?;
    let change = match step {
        ProgramStep::Start(_) => return Ok(None),
        ProgramStep::Assert { state, .. } => {
            let mut pane = pane.clone();
            // Only a program on real time can still be about to end.
            while running.real_time
                && *state != ProgramState::Running
                && !has_ended(&pane)
                && Instant::now() + REPORT_TIME < deadline
            {
                crate::rt::sleep(POLL).await;
                let panes = self::panes(client, session_id).await?;
                pane = panes
                    .into_iter()
                    .find(|now| now.id == pane.id)
                    .with_context(|| format!("pane {} was closed", pane.index))?;
            }
            return assert_state(state, &pane).map(|()| None);
        }
        ProgramStep::Advance { ms, .. } => Change::Advance(*ms),
        ProgramStep::Data { values, .. } => Change::Data(resolve(values, runtime_vars)),
        ProgramStep::Signal { signal, .. } => Change::Signal(*signal),
        ProgramStep::Slow { ms, bytes, .. } => Change::Slow {
            ms: *ms,
            bytes: *bytes,
        },
        ProgramStep::Crash { .. } => Change::Crash,
        ProgramStep::Exit { code, .. } => Change::Exit(*code),
    };
    ensure!(!running.gone, "the program in pane {} ended", pane.index);
    running.program.change(change).await?;
    Ok(None)
}

fn resolve(values: &BTreeMap<String, String>, vars: &RuntimeVars) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(key, value)| (key.clone(), vars.resolve_opt(value)))
        .collect()
}

/// Whether the server knows that the pane's process ended, and how.
fn has_ended(pane: &PaneSummary) -> bool {
    pane.state == PaneState::Exited && pane.state_reason.is_some()
}

fn assert_state(expected: &ProgramState, pane: &PaneSummary) -> Result<()> {
    let actual = match pane.state {
        PaneState::Running => "running".to_owned(),
        PaneState::Exited => pane
            .state_reason
            .clone()
            .unwrap_or_else(|| "exited".to_owned()),
    };
    // As the pane runtime words it.
    let (exited, killed) = ("process exited with status", "process terminated by signal");
    let wanted = match expected {
        ProgramState::Running => "running".to_owned(),
        ProgramState::Exited(None) => exited.to_owned(),
        ProgramState::Exited(Some(code)) => format!("{exited} {code}"),
        ProgramState::Killed(None) => killed.to_owned(),
        ProgramState::Killed(Some(signal)) => format!("{killed} {}", signal_description(*signal)),
    };
    let any = matches!(
        expected,
        ProgramState::Exited(None) | ProgramState::Killed(None)
    );
    if actual == wanted || (any && actual.starts_with(&wanted)) {
        return Ok(());
    }
    Err(StepFailure::assertion(
        format!(
            "assert-program: pane {}: expected '{wanted}', got '{actual}'",
            pane.index
        ),
        wanted,
        actual,
    )
    .into())
}

async fn begin(
    start: &StartProgram,
    client: &mut ExecutionClient,
    programs: &mut Programs,
    session_id: Uuid,
    runtime_vars: &mut RuntimeVars,
    deadline: Instant,
) -> Result<Option<String>> {
    ensure!(
        cfg!(unix),
        "start-program needs a Unix host: a Windows console rewrites what a program writes"
    );
    let given = resolve(&start.data, runtime_vars);
    let (name, model, data) = match &start.source {
        ProgramSource::Builtin(name) => (
            name.clone(),
            builtin::model(name).with_context(|| format!("unknown program '{name}'"))?,
            given,
        ),
        ProgramSource::Resource(resource) => {
            let script = script::load(&programs.read_resource(resource)?)
                .with_context(|| format!("program '{resource}'"))?;
            let mut data = script.data;
            data.extend(given);
            (resource.to_lowercase(), script.model, data)
        }
    };
    let mut machine = Machine::new(model, start.clock_ms, start.seed, data);

    let before = panes(client, session_id).await?;
    let place = target(&before, start.pane)?.id;
    let meeting = MeetingPlace::new()?;
    let listener = PrivateListener::bind(&IpcEndpoint::UnixSocket(meeting.socket()))?;
    let address = listener.unix_address()?;
    let pane_id = launch(client, session_id, place, start.split, &name, address).await?;
    let (stream, size) =
        crate::rt::timeout_at(deadline, meet(client, session_id, pane_id, listener))
            .await
            .context("the program's pane did not start before the playbook's timeout")??;
    drop(meeting);
    machine.resize(size.0, size.1);

    if start.split.is_none() {
        // The program stands where the pane it was started in stood.
        tabs_commands::client::close_pane_by_selector(
            client,
            Some(by_id(session_id)),
            by_id(place),
        )
        .await
        .map_err(|error| bmux_error::err!("replacing the pane failed: {error}"))?
        .map_err(|error| bmux_error::err!("replacing the pane failed: {error:?}"))?;
        programs.running.remove(&place);
    }
    tabs_commands::client::focus_pane_by_selector(client, Some(by_id(session_id)), by_id(pane_id))
        .await
        .map_err(|error| bmux_error::err!("focusing the program failed: {error}"))?
        .map_err(|error| bmux_error::err!("focusing the program failed: {error:?}"))?;
    let after = panes(client, session_id).await?;
    runtime_vars.pane_count = u32::try_from(after.len()).unwrap_or(u32::MAX);
    if let Some(pane) = after.iter().find(|pane| pane.id == pane_id) {
        runtime_vars.focused_pane = pane.index;
    }

    let program = Program::run(stream, machine, start.real_time.then_some(start.clock_ms));
    programs.running.insert(
        pane_id,
        Running {
            program,
            session_id,
            real_time: start.real_time,
            gone: false,
        },
    );
    Ok(Some(format!("pane_id={pane_id}")))
}

const fn by_id(id: Uuid) -> tabs_commands::Selector {
    tabs_commands::Selector {
        id: Some(id),
        name: None,
        index: None,
    }
}

async fn launch(
    client: &mut ExecutionClient,
    session_id: Uuid,
    place: Uuid,
    split: Option<SplitDirection>,
    name: &str,
    address: PathBuf,
) -> Result<Uuid> {
    let direction = match split {
        Some(SplitDirection::Horizontal) => tabs_commands::PaneDirection::Horizontal,
        Some(SplitDirection::Vertical) | None => tabs_commands::PaneDirection::Vertical,
    };
    let text = |path: PathBuf| {
        path.into_os_string()
            .into_string()
            .map_err(|_| bmux_error::err!("a program needs paths that are UTF-8"))
    };
    let ack = tabs_commands::client::launch_pane(
        client,
        Some(by_id(session_id)),
        Some(by_id(place)),
        direction,
        Some(name.to_owned()),
        text(crate::sandbox::bmux_executable()?)?,
        vec![PROGRAM_MODE.to_owned(), text(address)?],
    )
    .await
    .map_err(|error| bmux_error::err!("starting the program failed: {error}"))?
    .map_err(|error| bmux_error::err!("starting the program failed: {error:?}"))?;
    ack.pane_id.context("starting the program made no pane")
}

/// What the pane's process wrote before it ended: why it could not start. Empty if it wrote
/// nothing, or if that cannot be read, which must not hide how it ended.
async fn last_words(client: &mut ExecutionClient, session_id: Uuid, pane_id: Uuid) -> String {
    let Ok(snapshot) = client
        .attach_pane_snapshot(session_id, vec![pane_id], LAST_WORDS_BYTES)
        .await
    else {
        return String::new();
    };
    let output: Vec<u8> = snapshot
        .chunks
        .into_iter()
        .filter(|chunk| chunk.pane_id == pane_id)
        .flat_map(|chunk| chunk.data)
        .collect();
    message_of(&output)
}

/// The text of a message in a terminal's output, on one line.
fn message_of(output: &[u8]) -> String {
    // Wider than any message, so that no word is broken at the pane's edge.
    let Ok(mut grid) = bmux_terminal_grid::TerminalGridStream::new(
        4096,
        50,
        bmux_terminal_grid::GridLimits::default(),
    ) else {
        return String::new();
    };
    grid.process(output);
    let text = terminal_grid_rows_to_text(grid.grid().all_main_rows_slow());
    // The terminal may be raw already, where each line starts below the end of the last.
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The pane process's socket and its terminal's size, once it greets.
async fn meet(
    client: &mut ExecutionClient,
    session_id: Uuid,
    pane_id: Uuid,
    listener: PrivateListener,
) -> Result<(PrivateStream, (u16, u16))> {
    let accept = listener.accept();
    switchy_async::pin!(accept);
    let mut stream = loop {
        if let Ok(stream) = crate::rt::timeout(POLL * 10, &mut accept).await {
            break stream?;
        }
        let panes = panes(client, session_id).await?;
        let ended = panes
            .iter()
            .find(|pane| pane.id == pane_id && has_ended(pane));
        if let Some(pane) = ended {
            let reason = pane.state_reason.as_deref().unwrap_or_default();
            let said = last_words(client, session_id, pane_id).await;
            let separator = if said.is_empty() { "" } else { ": " };
            bail!("the program's pane ended before it started: {reason}{separator}{said}");
        }
    };
    // Nothing follows the greeting before the program is asked for something,
    // but for a new size, which the actor would miss if it was read here.
    let greeting = FromPane::Hello { cols: 0, rows: 0 }.encode().len();
    let mut bytes = vec![0; greeting];
    stream
        .read_exact(&mut bytes)
        .await
        .context("the program's pane did not greet")?;
    match FromPane::take(&mut bytes)? {
        Some(FromPane::Hello { cols, rows }) => Ok((stream, (cols, rows))),
        other => bail!("the program's pane greeted with {other:?}"),
    }
}

/// A private directory for the socket a pane process finds the engine by.
struct MeetingPlace(PathBuf);

impl MeetingPlace {
    fn new() -> Result<Self> {
        // Short, as a socket's path must be.
        let name = format!("bpp-{}", Uuid::new_v4().simple());
        let path = std::env::temp_dir().join(name);
        crate::sandbox::create_private_directory(&path)
            .with_context(|| format!("failed creating {}", path.display()))?;
        Ok(Self(path))
    }

    fn socket(&self) -> PathBuf {
        self.0.join("s")
    }
}

impl Drop for MeetingPlace {
    fn drop(&mut self) {
        // Both sides are connected by now, or never will be.
        let _ = std::fs::remove_file(self.socket());
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// Bring the programs of the attached session up to date with what the last step
/// did, and return once their panes show it.
///
/// Those of other sessions keep running. The playbook gave up its right to write
/// to their panes when it left, so no step can reach them until it is back, and
/// then they catch up with whatever happened to their panes meanwhile. The same
/// holds for panes that a zoomed one hides.
pub async fn settle(
    client: &mut ExecutionClient,
    inspector: &mut ScreenInspector,
    attached: Option<Uuid>,
) -> Result<()> {
    let Some(session_id) = attached else {
        return Ok(());
    };
    let programs = &mut inspector.programs;
    for pane_id in programs.running.keys().copied().collect::<Vec<_>>() {
        let Some(running) = programs
            .running
            .get_mut(&pane_id)
            .filter(|running| running.session_id == session_id && !running.gone)
        else {
            continue;
        };
        programs.last_marker += 1;
        let marker = programs.last_marker;
        let sent = client
            .pane_direct_input(session_id, pane_id, input::marker(marker))
            .await;
        if let Err(error) = &sent {
            // The attachment may not write: that says nothing about the program.
            if is_refusal(error) && session_exists(client, session_id).await? {
                bail!("the program's input was refused: {error}");
            }
            // A pane whose program ended takes no input, some time before the
            // server says that it ended.
            let fate = fate(client, session_id, pane_id)
                .await
                .with_context(|| format!("input failed: {error}"))?;
            match fate {
                Fate::Ended => {}
                Fate::Hidden => continue,
                Fate::Closed => {
                    programs.running.remove(&pane_id);
                    continue;
                }
            }
        }
        if !running.program.settle(marker).await? {
            match fate(client, session_id, pane_id).await? {
                Fate::Ended => running.gone = true,
                // How it ended is seen once its pane is shown.
                Fate::Hidden => {}
                Fate::Closed => {
                    programs.running.remove(&pane_id);
                }
            }
        }
    }
    Ok(())
}

/// Whether the server did not let this client do something, or no longer knows
/// what it is attached to.
const fn is_refusal(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::ServerError {
            code: ErrorCode::InvalidRequest | ErrorCode::PermissionDenied,
            ..
        }
    )
}

async fn session_exists(client: &mut ExecutionClient, session_id: Uuid) -> Result<bool> {
    Ok(sessions_state::client::list_sessions(client)
        .await
        .map_err(|error| bmux_error::err!("listing the sessions failed: {error}"))?
        .iter()
        .any(|session| session.id == session_id))
}

/// Whether the session has this pane, shown or not.
async fn pane_exists(
    client: &mut ExecutionClient,
    session_id: Uuid,
    pane_id: Uuid,
) -> Result<bool> {
    match pane_runtime_state::client::list_panes(client, Some(session_id))
        .await
        .map_err(|error| bmux_error::err!("listing the panes failed: {error}"))?
    {
        Ok(list) => Ok(list.panes.iter().any(|pane| pane.id == pane_id)),
        Err(pane_runtime_state::PaneStateError::SessionNotFound) => Ok(false),
        Err(error) => bail!("listing the panes failed: {error:?}"),
    }
}

/// What became of a pane whose program is gone or takes no input; waits until
/// the server knows how the program ended. The pane showed its last output
/// before that.
async fn fate(client: &mut ExecutionClient, session_id: Uuid, pane_id: Uuid) -> Result<Fate> {
    let bound = Instant::now() + END_BOUND;
    loop {
        let panes = match client.attach_layout(session_id).await {
            Ok(layout) => layout.panes,
            Err(ClientError::ServerError {
                code: ErrorCode::NotFound | ErrorCode::InvalidRequest,
                ..
            }) if !session_exists(client, session_id).await? => return Ok(Fate::Closed),
            Err(error) => bail!("layout failed: {error}"),
        };
        // The layout has only the panes that are shown.
        let Some(pane) = panes.iter().find(|pane| pane.id == pane_id) else {
            return Ok(if pane_exists(client, session_id, pane_id).await? {
                Fate::Hidden
            } else {
                Fate::Closed
            });
        };
        if has_ended(pane) {
            return Ok(Fate::Ended);
        }
        ensure!(
            Instant::now() < bound,
            "the program in pane {} is gone, but its process did not end",
            pane.index
        );
        crate::rt::sleep(POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::message_of;

    #[test]
    fn a_programs_message_is_read_from_its_raw_terminal() {
        assert_eq!(
            message_of(
                b"\x1b[1;31mError:\x1b[0m the playbook of this program is gone\n\nCaused by:\n    path must be shorter\r\n"
            ),
            "Error: the playbook of this program is gone Caused by: path must be shorter"
        );
        let long = "word ".repeat(200);
        assert_eq!(message_of(long.as_bytes()), long.trim_end());
        assert_eq!(message_of(b""), "");
        assert_eq!(message_of(b"\x1b[?25l\r\n"), "");
    }
}
