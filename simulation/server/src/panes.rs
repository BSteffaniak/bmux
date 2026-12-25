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
use sim_support::invariants::checked;
use switchy_pty::simulator::{self, Process};
use switchy_thread::sync::Arc;
use switchy_uuid::Uuid;

use crate::{Connected, Invariant, Machine, connect, draw, host::SETTLE, one_in};

/// Where the plugins keep what they keep.
const DATA: &str = "/state/plugins";
const SETTINGS: &str = "[terminal]\nshell = \"sh\"\n";

/// Load the plugins into `server`, as a server program does before it accepts clients.
pub async fn load(server: &BmuxServer) -> Result<Arc<TestHost>, String> {
    let settings = bmux_toml::from_str(SETTINGS).map_err(|error| error.to_string())?;
    let mut host = TestHost::in_data_dir(Mode::Bundled, DATA.into())
        .on_server(server.plugin_event_bus(), server.extension_points())
        .map_err(|error| error.to_string())?
        .host_port(server.host_port_binder())
        .settings("bmux.pane_runtime", settings);
    for plugin in [
        bmux_sessions_plugin::plugin_crate(),
        bmux_contexts_plugin::plugin_crate(),
        bmux_clients_plugin::plugin_crate(),
        bmux_pane_runtime_plugin::plugin_crate(),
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

/// A pane, and [`Connected::downs`] of the client that opened it.
#[derive(Clone, Copy)]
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
enum Lost {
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
    while number < lines {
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
        match type_line(&machine, &mut current, &format!("{id}-{number}")).await {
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
fn lost(machine: &Machine, current: &Connected, what: &str, error: impl std::fmt::Debug) -> Lost {
    if machine.unbroken_since(current.downs) {
        machine.fail(
            Invariant::Echoed,
            format!("{what} failed on a running server: {error:?}"),
        );
        Lost::Violated
    } else {
        Lost::Server
    }
}

/// The pane the clients share on this server, opened by the first that needs it.
async fn shared_pane(machine: &Machine, current: &mut Connected) -> Result<Pane, Lost> {
    let mut shared = machine.pane.lock().await;
    if let Some((downs, pane)) = *shared
        && downs == current.downs
    {
        return Ok(pane);
    }
    let opened =
        match pane_runtime_commands::client::new_session_with_runtime(&mut current.client, None)
            .await
        {
            Ok(Ok(opened)) => opened,
            Ok(Err(error)) => return Err(lost(machine, current, "opening a session", error)),
            Err(error) => return Err(lost(machine, current, "opening a session", error)),
        };
    let session = opened.session_id;
    let listed =
        match pane_runtime_state::client::list_panes(&mut current.client, Some(session)).await {
            Ok(Ok(listed)) => listed.panes,
            Ok(Err(error)) => return Err(lost(machine, current, "listing panes", error)),
            Err(error) => return Err(lost(machine, current, "listing panes", error)),
        };
    let [only] = listed.as_slice() else {
        return Err(lost(machine, current, "a new session's one pane", listed));
    };
    let pane = Pane {
        session,
        pane: only.id,
    };
    *shared = Some((current.downs, pane));
    drop(shared);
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
            Err(error) => return Err(lost(machine, current, "attaching", error)),
        }
    }
    let data = format!("{line}\n").into_bytes();
    match attach_runtime_commands::client::attach_input(&mut current.client, session, data).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => return Err(lost(machine, current, "typing", error)),
        Err(error) => return Err(lost(machine, current, "typing", error)),
    }
    let expected = format!("got:{line}");
    let deadline = switchy_time::Instant::now() + SETTLE;
    loop {
        let screen =
            match pane_runtime_state::client::pane_screen_text(&mut current.client, session, pane)
                .await
            {
                Ok(Ok(screen)) => screen.text,
                Ok(Err(error)) => return Err(lost(machine, current, "reading a screen", error)),
                Err(error) => return Err(lost(machine, current, "reading a screen", error)),
            };
        if screen.lines().any(|shown| shown.trim_end() == expected) {
            return Ok(());
        }
        if deadline.remaining().is_zero() {
            let what = format!("{expected:?} on the screen {screen:?}");
            return Err(lost(machine, current, "finding", what));
        }
        switchy_async::time::sleep(Duration::from_millis(20)).await;
    }
}
