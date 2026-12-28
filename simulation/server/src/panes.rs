//! The plugins that give the server its panes, and the clients that use them.

use std::time::Duration;

use bmux_ipc::InvokeServiceKind;
use bmux_pane_runtime_plugin_api::{
    attach_runtime_commands, pane_runtime_commands, pane_runtime_state,
};
use bmux_pane_runtime_plugin_client::{AttachGrantTarget, grant_and_open};
use bmux_plugin_sdk::{HostServiceOwnedRequest, ServiceKind};
use bmux_plugin_test::{Mode, TestHost};
use bmux_server::BmuxServer;
use bmux_session_models::SessionSelector;
use bmux_snapshot_plugin_api::snapshot_commands;
use sim_support::invariants::checked;
use switchy_pty::simulator::{self, Process};
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};
use switchy_uuid::Uuid;

use bmux_recording_bridge::RECORDING_PLUGIN_ID;

use crate::{Connected, Invariant, Machine, connect, draw, host::SETTLE, one_in, recordings};

/// Where the plugins keep what they keep.
const DATA: &str = "/state/plugins";
const SETTINGS: &str = "[terminal]\nshell = \"sh\"\n";
/// A short window, for more saves between and during crashes.
const SNAPSHOT_SETTINGS: &str = "debounce-ms = 100\n";
/// The time within which a change is saved, whatever changes after it: ten windows, and time to
/// notice and to save.
pub const SAVED_WITHIN: Duration = Duration::from_secs(3);

/// Load the plugins into `server`, as a server program does before it accepts clients.
pub async fn load(server: &BmuxServer) -> Result<Arc<TestHost>, String> {
    let settings = bmux_toml::from_str(SETTINGS).map_err(|error| error.to_string())?;
    let saving = bmux_toml::from_str(SNAPSHOT_SETTINGS).map_err(|error| error.to_string())?;
    let recording = recordings::ports()?;
    let mut host = TestHost::in_data_dir(Mode::Bundled, DATA.into())
        .on_server(server.plugin_event_bus(), server.extension_points())
        .map_err(|error| error.to_string())?
        .host_port(server.host_port_binder())
        .host_port_for(RECORDING_PLUGIN_ID, recording.bridge)
        .host_port_for("bmux.pane_runtime", recording.producer)
        .settings("bmux.pane_runtime", settings)
        .settings("bmux.snapshot", saving);
    for plugin in [
        bmux_sessions_plugin::plugin_crate(),
        bmux_contexts_plugin::plugin_crate(),
        bmux_clients_plugin::plugin_crate(),
        bmux_permissions_plugin::plugin_crate(),
        bmux_snapshot_plugin::plugin_crate(),
        bmux_pane_runtime_plugin::plugin_crate(),
        // A server has no tabs plugin without it, and its catalog is restored before the tabs.
        bmux_workspaces_plugin::plugin_crate(),
        bmux_tabs_plugin::plugin_crate(),
        bmux_recording_plugin::plugin_crate(),
        bmux_playbook_plugin::plugin_crate(),
    ] {
        host = host.load(plugin).await.map_err(|error| error.to_string())?;
    }
    let host = Arc::new(host.start().await.map_err(|error| error.to_string())?);
    route(server, &host).map_err(|error| format!("{error:#}"))?;
    Ok(host)
}

/// Route clients' calls to what the plugins provide, each made for the client that sent it.
fn route(server: &BmuxServer, host: &Arc<TestHost>) -> bmux_error::Result<()> {
    let routes = host.provided_services().iter().filter_map(|service| {
        let kind = match service.kind {
            ServiceKind::Command => InvokeServiceKind::Command,
            ServiceKind::Query => InvokeServiceKind::Query,
            ServiceKind::Event => return None,
        };
        Some((service, kind))
    });
    for (service, kind) in routes {
        let to = Arc::downgrade(host);
        let service_kind = service.kind;
        server.register_checked_service_handler_with_metadata(
            service.capability.as_str(),
            kind,
            service.interface_id.as_str(),
            "*",
            move |route, context, payload| {
                let to = to.clone();
                async move {
                    let services = to
                        .upgrade()
                        .ok_or_else(|| std::io::Error::other("the plugins are gone"))?
                        .services_as_client(context.client_id().0);
                    let answer = services
                        .call_service_async(HostServiceOwnedRequest::new(
                            route.capability,
                            service_kind,
                            route.interface_id,
                            route.operation,
                            payload,
                        ))
                        .await
                        .map_err(|error| std::io::Error::other(error.to_string()))?;
                    Ok(answer.into())
                }
            },
        )?;
    }
    Ok(())
}

/// Stop the plugins, as a server that stops does.
pub async fn unload(host: Arc<TestHost>) -> Result<(), String> {
    Arc::try_unwrap(host)
        .map_err(|_| "a call still holds the plugins".to_string())?
        .shutdown()
        .await
        .map_err(|error| error.to_string())
}

/// Close the terminals a dead server held, as the operating system does.
pub fn close_terminals() {
    let held: Vec<String> = simulator::snapshot()
        .terminals
        .into_iter()
        .filter(|terminal| terminal.master_handles > 0)
        .map(|terminal| terminal.name)
        .collect();
    simulator::close_masters(&held);
}

/// The shell panes run: it answers each line with `got:<line>`.
pub fn shell(process: &mut Process) -> i32 {
    let mut typed = Vec::new();
    let mut buffer = [0_u8; 256];
    loop {
        match process.read(&mut buffer) {
            Ok(0) | Err(_) => return 0,
            Ok(read) => typed.extend_from_slice(&buffer[..read]),
        }
        while let Some(end) = typed.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = typed.drain(..=end).collect();
            let answer = [b"got:", line.as_slice()].concat();
            if process.write(&answer).is_err() {
                return 1;
            }
        }
    }
}

/// The panes the machine's clients opened.
#[derive(Default)]
pub struct Panes {
    /// The one the clients share, and [`Machine::downs`] when it was last used.
    shared: switchy_async::sync::Mutex<Option<(u64, Pane)>>,
    /// Those opened, each with [`Machine::downs`] then.
    opened: Mutex<Vec<(u64, Pane)>>,
    /// Those every server from now on has: invariant 10.
    kept: Mutex<Vec<Pane>>,
}

impl Panes {
    fn kept(&self) -> MutexGuard<'_, Vec<Pane>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn opened(&self) -> MutexGuard<'_, Vec<(u64, Pane)>> {
        self.opened.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The panes opened on the server that is up since `downs` was read.
    pub fn seen(&self, downs: u64) -> Vec<Pane> {
        self.opened()
            .iter()
            .filter_map(|(opened, pane)| (*opened == downs).then_some(*pane))
            .collect()
    }

    /// `panes` are saved: every server from now on has them.
    pub fn keep(&self, panes: impl IntoIterator<Item = Pane>) {
        let mut kept = self.kept();
        for pane in panes {
            if !kept.contains(&pane) {
                kept.push(pane);
            }
        }
    }
}

/// Whether a server that just started has every pane it should: invariant 10.
pub async fn check_kept(machine: &Machine) {
    let kept = machine.panes.kept().clone();
    if kept.is_empty() {
        return;
    }
    let Some(mut current) = connect(machine, "returning").await else {
        return;
    };
    for Pane { session, pane } in kept {
        checked(Invariant::Restored);
        let listed = pane_runtime_state::client::list_panes(&mut current.client, Some(session));
        match listed.await {
            Ok(Ok(listed)) if listed.panes.iter().any(|listed| listed.id == pane) => {}
            other => machine.fail(
                Invariant::Restored,
                format!("session {session} was saved with pane {pane}, and now has {other:?}"),
            ),
        }
    }
}

/// A pane of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pane {
    session: Uuid,
    pane: Uuid,
}

/// A connection, and the session it is attached to.
struct Attached {
    connected: Connected,
    session: Option<Uuid>,
}

/// What came of asking a server for something.
pub enum Lost {
    /// The server went away.
    Server,
    /// A violation, which was recorded.
    Violated,
}

/// One client that types `lines` lines into the pane its machine's clients share, over however
/// many connections it takes.
pub async fn client(machine: Arc<Machine>, id: u64, lines: u64) {
    let name = format!("typist-{id}");
    let mut connection: Option<Attached> = None;
    let mut number = 0;
    // Told apart, as a screen that was restored still shows the last one's.
    let mut attempt = 0;
    while number < lines {
        attempt += 1;
        if one_in(5) {
            // It leaves, and comes back.
            connection = None;
        }
        let mut current = match connection.take() {
            Some(current) => current,
            None => match connect(&machine, &name).await {
                Some(connected) => Attached {
                    connected,
                    session: None,
                },
                None => return,
            },
        };
        match type_line(&machine, &mut current, &format!("{id}-{number}-{attempt}")).await {
            Ok(()) => {
                connection = Some(current);
                number += 1;
            }
            Err(Lost::Server) => {}
            Err(Lost::Violated) => return,
        }
        if one_in(3) {
            switchy_async::time::sleep(Duration::from_millis(draw(30))).await;
        }
    }
}

/// Judge a call's failure: only a server that went down excuses it.
pub fn lost(
    machine: &Machine,
    invariant: Invariant,
    current: &Connected,
    what: &str,
    error: impl std::fmt::Debug,
) -> Lost {
    if machine.unbroken_since(current.downs) {
        machine.fail(
            invariant,
            format!("{what} failed on a running server: {error:?}"),
        );
        Lost::Violated
    } else {
        Lost::Server
    }
}

/// Whether `answer` is that the system could not start a process, which a run whose terminals
/// have faults (`SIMULATOR_PTY_FAULTS`) makes happen. Only the simulated kernel says this, so
/// nothing else is excused.
pub fn no_process(answer: &impl std::fmt::Debug) -> bool {
    format!("{answer:?}").contains("simulated fault: cannot start another process")
}

/// Whether `answer` is that a line may not have arrived, as the pane took no input for two
/// seconds. A shell here always reads, but where terminals have faults (`SIMULATOR_PTY_FAULTS`)
/// a write that is interrupted or cut short takes the server more turns, on a machine where one
/// may last long.
fn not_confirmed(answer: &impl std::fmt::Debug) -> bool {
    let answer = format!("{answer:?}");
    // simulation-safe: a setting of the run, which its machine has no variable for
    std::env::var_os("SIMULATOR_PTY_FAULTS").is_some()
        && (answer.contains("the pane stopped reading its input; delivery unconfirmed")
            || answer.contains("the pane is not reading its input; input not delivered"))
}

/// The pane the clients share, opened by the first that needs it: again when its server died
/// before it was saved.
async fn shared_pane(machine: &Machine, current: &mut Connected) -> Result<Pane, Lost> {
    let mut shared = machine.panes.shared.lock().await;
    if let Some((downs, pane)) = *shared
        && (downs == current.downs || machine.panes.kept().contains(&pane))
    {
        *shared = Some((current.downs, pane));
        return Ok(pane);
    }
    let opened = loop {
        let answer =
            pane_runtime_commands::client::new_session_with_runtime(&mut current.client, None)
                .await;
        match answer {
            Ok(Ok(opened)) => break opened,
            // Its shell could not start, so there is no session: somebody asks again.
            Ok(Err(error)) if no_process(&error) => {}
            Ok(Err(error)) => return Err(lost(machine, Invariant::Echoed, current, "opening a session", error)),
            Err(error) => return Err(lost(machine, Invariant::Echoed, current, "opening a session", error)),
        }
    };
    let session = opened.session_id;
    let listed =
        match pane_runtime_state::client::list_panes(&mut current.client, Some(session)).await {
            Ok(Ok(listed)) => listed.panes,
            Ok(Err(error)) => return Err(lost(machine, Invariant::Echoed, current, "listing panes", error)),
            Err(error) => return Err(lost(machine, Invariant::Echoed, current, "listing panes", error)),
        };
    let [only] = listed.as_slice() else {
        return Err(lost(machine, Invariant::Echoed, current, "a new session's one pane", listed));
    };
    let pane = Pane {
        session,
        pane: only.id,
    };
    machine.panes.opened().push((current.downs, pane));
    *shared = Some((current.downs, pane));
    drop(shared);
    if one_in(2) {
        match snapshot_commands::client::save_now(&mut current.client).await {
            Ok(Ok(_)) => machine.panes.keep([pane]),
            Ok(Err(error)) => return Err(lost(machine, Invariant::Echoed, current, "saving", error)),
            Err(error) => return Err(lost(machine, Invariant::Echoed, current, "saving", error)),
        }
    }
    Ok(pane)
}

/// Type `line` into the shared pane, and wait until its answer is on the screen: invariant 9.
async fn type_line(machine: &Machine, client: &mut Attached, line: &str) -> Result<(), Lost> {
    let current = &mut client.connected;
    let Pane { session, pane } = shared_pane(machine, current).await?;
    checked(Invariant::Echoed);
    if client.session != Some(session) {
        let target = AttachGrantTarget::Session(SessionSelector::ById(session));
        match grant_and_open(&mut current.client, &target).await {
            Ok(_) => client.session = Some(session),
            Err(error) => return Err(lost(machine, Invariant::Echoed, current, "attaching", error)),
        }
    }
    let mut data = format!("{line}\n").into_bytes();
    let deadline = switchy_time::Instant::now() + SETTLE;
    // Held by the client that restarts the pane, so that none restarts what another just did.
    let mut repairing = None;
    loop {
        let answer = attach_runtime_commands::client::attach_input(
            &mut current.client,
            session,
            data.clone(),
        )
        .await;
        match answer {
            Ok(Ok(_)) => break,
            Ok(Err(error)) if no_process(&error) && repairing.is_none() => {
                repairing = Some(machine.panes.shared.lock().await);
            }
            // The pane came back without its shell, and says why: somebody restarts it.
            Ok(Err(error)) if no_process(&error) => {
                let answer = pane_runtime_commands::client::restart_pane(
                    &mut current.client,
                    session,
                    Some(pane),
                )
                .await;
                match answer {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => return Err(lost(machine, Invariant::Echoed, current, "restarting a pane", error)),
                    Err(error) => return Err(lost(machine, Invariant::Echoed, current, "restarting a pane", error)),
                }
            }
            Ok(Err(error)) => return Err(lost(machine, Invariant::Echoed, current, "typing", error)),
            // Whoever typed it types it again, on a line of its own: a part of it may be there.
            // A pane that takes nothing for long is a finding, with faults too.
            Err(error) if not_confirmed(&error) && !deadline.remaining().is_zero() => {
                data = format!("\n{line}\n").into_bytes();
                switchy_async::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => return Err(lost(machine, Invariant::Echoed, current, "typing", error)),
        }
    }
    drop(repairing);
    let expected = format!("got:{line}");
    let deadline = switchy_time::Instant::now() + SETTLE;
    loop {
        let screen =
            match pane_runtime_state::client::pane_screen_text(&mut current.client, session, pane)
                .await
            {
                Ok(Ok(screen)) => screen.text,
                Ok(Err(error)) => return Err(lost(machine, Invariant::Echoed, current, "reading a screen", error)),
                Err(error) => return Err(lost(machine, Invariant::Echoed, current, "reading a screen", error)),
            };
        if screen.lines().any(|shown| shown.trim_end() == expected) {
            return Ok(());
        }
        if deadline.remaining().is_zero() {
            let what = format!("{expected:?} on the screen {screen:?}");
            return Err(lost(machine, Invariant::Echoed, current, "finding", what));
        }
        switchy_async::time::sleep(Duration::from_millis(20)).await;
    }
}
