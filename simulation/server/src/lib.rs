//! Deterministic simulation testing for bmux's server and its clients.
//!
//! Each simvar run has one machine: a real `bmux_server` with an executor of its own, reached
//! by several real `bmux_client`s over simulated local sockets (a Unix socket on Linux or
//! macOS, a named pipe on Windows). Clients append entries to a journal the server keeps on
//! the simulated disk, disconnect and come back; the server is killed and started again under
//! them, sometimes by a power cut, and stopped at the end. Reads and writes may be short, and
//! buffers small. The seed decides every interleaving, fault and delay.
//!
//! The journal stands in for a plugin; everything between the two ends of a call is bmux's own.
//! In half the runs the server also has the real plugins behind panes, and two clients type
//! into one (`panes`) while a third makes, names, moves and closes tabs (`tabs`), a fourth records
//! (`recordings`) and a fifth has playbooks run (`playbooks`).
//!
//! Invariants checked:
//!
//! 1. A running server accepts and greets every client that reaches it.
//! 2. An answer is the answer to the request it was sent for.
//! 3. An answered entry is in the journal exactly once, whatever crashed since; one that was
//!    never answered is there at most once.
//! 4. One client's entries are in the journal in the order it sent them.
//! 5. Nothing but a crash or a request to stop ends a server.
//! 6. A server asked to stop does, without error, and its clients see it go.
//! 7. Every simulated thread ends with the run.
//! 8. The machine's programs have one identity, whichever starts first and whatever cut the
//!    power since.
//! 9. A pane opens on a running server, and what any client types into it is answered on its
//!    screen.
//! 10. Every server after a session was saved, or after a server that had it was asked to stop
//!     or was up for the time a change is saved in, has that session and its pane, whatever
//!     happened since.
//! 11. A client's tabs are listed with the names and in the order it was last answered; after a
//!     restart, those saved are, as they were then or were answered since.
//! 12. Every server lists the recordings started before it, each ended. One that was stopped, by a
//!     client or with its server, holds every event answered, in order; one that was cut short
//!     holds those answered two seconds before, and none without the ones before it.
//! 13. A playbook the server runs plays as many actions as it was allowed, and settles when it is
//!     stopped, whatever its program does; what it ran in is gone then. No program outlives its
//!     server.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

pub mod host;
mod panes;
mod playbooks;
mod recordings;
mod tabs;

use std::{collections::BTreeMap, io, time::Duration};

use bmux_client::BmuxClient;
use bmux_config::{ConfigPaths, principal_id};
use bmux_ipc::{InvokeServiceKind, IpcEndpoint};
use host::{APPEND, CAPABILITY, INTERFACE, Process, READ, SETTLE};
use sim_support::invariants::{checked, violated};
use simvar::{Sim, SimBootstrap, SimConfig};
use switchy_local_socket::simulator as sockets;
use switchy_thread::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use switchy_uuid::Uuid;

/// The invariants a run checks (see the crate documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Invariant {
    /// 1.
    Greeted,
    /// 2.
    OwnAnswer,
    /// 3.
    Kept,
    /// 4.
    InOrder,
    /// 5.
    StaysUp,
    /// 6.
    Stops,
    /// 7.
    ThreadsEnd,
    /// 8.
    OneIdentity,
    /// 9.
    Echoed,
    /// 10.
    Restored,
    /// 11.
    Arranged,
    /// 12.
    Recorded,
    /// 13.
    Played,
}

impl sim_support::invariants::Invariant for Invariant {
    const ALL: &'static [Self] = &[
        Self::Greeted,
        Self::OwnAnswer,
        Self::Kept,
        Self::InOrder,
        Self::StaysUp,
        Self::Stops,
        Self::ThreadsEnd,
        Self::OneIdentity,
        Self::Echoed,
        Self::Restored,
        Self::Arranged,
        Self::Recorded,
        Self::Played,
    ];

    fn statement(self) -> &'static str {
        match self {
            Self::Greeted => "a running server greets every client that reaches it",
            Self::OwnAnswer => "an answer is the answer to its own request",
            Self::Kept => "an answered entry is kept once; an unanswered one at most once",
            Self::InOrder => "one client's entries are kept in the order it sent them",
            Self::StaysUp => "nothing but a crash or a request to stop ends a server",
            Self::Stops => "a server asked to stop does, and its clients see it go",
            Self::ThreadsEnd => "every simulated thread ends with the run",
            Self::OneIdentity => "a machine's programs have one identity",
            Self::Echoed => "what a client types is answered on the pane's screen",
            Self::Restored => "a saved session and its pane are there after every restart",
            Self::Arranged => "tabs are named and ordered as their client was last answered",
            Self::Recorded => "recordings outlast their server, with what it had written",
            Self::Played => "a playbook plays as told, settles and leaves no program behind",
        }
    }

    fn numbered(self) -> bool {
        true
    }
}

/// The simvar bootstrap: one client per run drives the workload.
#[derive(Debug, Default, Clone, Copy)]
pub struct ServerBootstrap;

impl SimBootstrap for ServerBootstrap {
    fn build_sim(&self, mut config: SimConfig) -> SimConfig {
        config.duration = Duration::from_hours(24);
        config
    }

    fn on_start(&self, sim: &mut impl Sim) {
        sim.client("server-workload", async move {
            run_workload().await.map_err(|violations| {
                Box::new(io::Error::other(violations.join("\n")))
                    as Box<dyn std::error::Error + Send>
            })
        });
    }
}

pub(crate) fn draw(bound: u64) -> u64 {
    draw_from("server_workload", bound)
}

fn draw_from(stream: &str, bound: u64) -> u64 {
    switchy_simulation::stream(stream)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(bound.max(1))
}

/// Whether something that happens one time in `n` happens now.
fn one_in(n: u64) -> bool {
    draw(n) == 0
}

fn one_in_of(stream: &str, n: u64) -> bool {
    draw_from(stream, n) == 0
}

/// Whether this run's server has panes: from a stream of its own, so that runs without them draw
/// what they always did. `SERVER_SIM_PANES` (0 or 1) decides it for a replay.
fn draws_panes() -> bool {
    // simulation-safe: an input from the host, in the run's replay command when set
    std::env::var("SERVER_SIM_PANES").ok().map_or_else(
        || {
            switchy_simulation::stream("server_panes")
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .below(2)
                == 0
        },
        |value| value == "1",
    )
}

/// The systems a run may be, drawn with equal chance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum System {
    Linux,
    MacOs,
    Windows,
}

/// What the run's clients and its operator share.
struct Machine {
    endpoint: IpcEndpoint,
    /// How many times the server was killed or stopped: a call that failed while this moved may
    /// have failed because of it.
    downs: AtomicU64,
    up: AtomicBool,
    /// The identity its programs have, once one has it.
    identity: Mutex<Option<Uuid>>,
    /// The panes its clients opened.
    panes: panes::Panes,
    /// The tabs its tab client keeps.
    tabs: tabs::Tabs,
    /// What its recorder recorded.
    recordings: recordings::Recordings,
    /// The playbooks its server runs.
    playbooks: Arc<playbooks::Playbooks>,
    /// Whether its server has the plugins that give it panes.
    with_panes: bool,
    violations: Mutex<Vec<String>>,
}

impl Machine {
    fn fail(&self, invariant: Invariant, what: impl std::fmt::Display) {
        self.violations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(violated(invariant, what));
    }

    /// Whether the server that was up when `downs` was read still is.
    fn unbroken_since(&self, downs: u64) -> bool {
        self.up.load(Ordering::SeqCst) && self.downs.load(Ordering::SeqCst) == downs
    }

    fn goes_down(&self) {
        self.up.store(false, Ordering::SeqCst);
        self.recordings.goes_down();
        self.downs.fetch_add(1, Ordering::SeqCst);
    }
}

/// An entry a client sent, and whether the server answered it.
struct Sent {
    entry: String,
    answered: bool,
}

/// How long a client waits for an answer: longer than any call takes, so one that runs out of
/// it was lost.
///
/// The slowest call sends the largest entry (32 KiB) and is answered with it, through the
/// smallest socket buffer (16 bytes): 4096 buffers full, each a turn of the client and of the
/// server on the one executor they share with three more clients doing the same. That took up to
/// 38 ms a buffer, 155 s a call, in 40 runs where every call was that one (133 s in the drawn run
/// that showed it). This is about four times that.
const ANSWER: Duration = Duration::from_mins(10);

/// A connection, and [`Machine::downs`] before it was made.
struct Connected {
    client: BmuxClient,
    downs: u64,
}

/// The identity a program that starts now has: invariant 8.
async fn identity(machine: &Machine, name: &str) -> Option<Uuid> {
    checked(Invariant::OneIdentity);
    // On a thread, so that programs starting at once race for it.
    let loaded = switchy_async::task::spawn_blocking(|| {
        principal_id::load_or_create(&ConfigPaths::default())
    })
    .await;
    let id = match loaded {
        Ok(Ok(id)) => id,
        Ok(Err(error)) => {
            machine.fail(Invariant::OneIdentity, format!("{name} has none: {error}"));
            return None;
        }
        Err(error) => {
            machine.fail(Invariant::OneIdentity, format!("{name} died: {error}"));
            return None;
        }
    };
    let known = *machine
        .identity
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert(id);
    if known != id {
        machine.fail(
            Invariant::OneIdentity,
            format!("{name} is {id}, others are {known}"),
        );
    }
    Some(id)
}

/// How long a server waits for a client's greeting before it hangs up
/// (`DEFAULT_HANDSHAKE_TIMEOUT`). A starting server shares the one executor with every client
/// that waited for it, which has taken a greeting 4.9 s.
const GREETING: Duration = Duration::from_secs(5);

/// Connect, waiting out a server that is down.
async fn connect(machine: &Machine, name: &str) -> Option<Connected> {
    let id = identity(machine, name).await?;
    let deadline = switchy_time::Instant::now() + SETTLE;
    while !deadline.remaining().is_zero() {
        let downs = machine.downs.load(Ordering::SeqCst);
        let up = machine.up.load(Ordering::SeqCst);
        let started = switchy_time::Instant::now();
        match BmuxClient::connect_with_principal(&machine.endpoint, ANSWER, name, id).await {
            Ok(client) => {
                checked(Invariant::Greeted);
                return Some(Connected { client, downs });
            }
            Err(error)
                if up
                    && machine.unbroken_since(downs)
                    && !is_busy(&error)
                    && started.elapsed() < GREETING =>
            {
                machine.fail(
                    Invariant::Greeted,
                    format!("{name} could not connect to a running server: {error:?}"),
                );
                return None;
            }
            Err(_) => switchy_async::time::sleep(Duration::from_millis(1 + draw(40))).await,
        }
    }
    machine.fail(Invariant::Greeted, format!("{name} never got through"));
    None
}

/// Whether another client had the pipe's waiting instance.
fn is_busy(error: &bmux_client::ClientError) -> bool {
    format!("{error:?}").contains("231")
}

/// One client: appends its entries over however many connections it takes.
async fn client(machine: Arc<Machine>, id: u64, entries: u64) -> Vec<Sent> {
    let name = format!("client-{id}");
    let mut sent = Vec::new();
    let mut connection: Option<Connected> = None;
    for number in 0..entries {
        if one_in(5) {
            // It leaves, and comes back.
            connection = None;
        }
        let mut current = match connection.take() {
            Some(current) => current,
            None => match connect(&machine, &name).await {
                Some(current) => current,
                None => break,
            },
        };
        // Entries of all sizes, some larger than any buffer.
        let padding = "x".repeat(usize::try_from(draw(1 << draw(16))).unwrap_or(0));
        let entry = format!("{id}:{number}:{padding}");
        let answer = current
            .client
            .invoke_service_raw(
                CAPABILITY,
                InvokeServiceKind::Command,
                INTERFACE,
                APPEND,
                entry.clone().into_bytes(),
            )
            .await;
        let answered = match answer {
            Ok(answer) => {
                checked(Invariant::OwnAnswer);
                if answer != entry.as_bytes() {
                    machine.fail(
                        Invariant::OwnAnswer,
                        format!("{name}'s entry {number} was answered with another's"),
                    );
                }
                connection = Some(current);
                true
            }
            Err(error) => {
                if machine.unbroken_since(current.downs) {
                    machine.fail(
                        Invariant::Kept,
                        format!("{name}'s entry {number} failed on a running server: {error:?}"),
                    );
                }
                false
            }
        };
        sent.push(Sent { entry, answered });
        if one_in(3) {
            switchy_async::time::sleep(Duration::from_millis(draw(30))).await;
        }
    }
    sent
}

/// Invariants 3 and 4 over the journal's `kept` contents.
fn check_journal(machine: &Machine, kept: &[u8], sent: &[Vec<Sent>]) {
    checked(Invariant::Kept);
    checked(Invariant::InOrder);
    let kept = String::from_utf8_lossy(kept);
    let mut places: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (place, entry) in kept.lines().enumerate() {
        places.entry(entry).or_default().push(place);
    }
    for (id, sent) in sent.iter().enumerate() {
        let mut last = None;
        for (number, Sent { entry, answered }) in sent.iter().enumerate() {
            let places = places.remove(entry.as_str()).unwrap_or_default();
            if places.len() > 1 || (*answered && places.is_empty()) {
                machine.fail(
                    Invariant::Kept,
                    format!(
                        "client {id}'s entry {number} (answered: {answered}) was kept {} times",
                        places.len()
                    ),
                );
            }
            if let Some(place) = places.first().copied() {
                if last.is_some_and(|last| place < last) {
                    machine.fail(
                        Invariant::InOrder,
                        format!("client {id}'s entry {number} was kept before an earlier one"),
                    );
                }
                last = Some(place);
            }
        }
    }
    if let Some(entry) = places.keys().next() {
        let start: String = entry.chars().take(40).collect();
        machine.fail(
            Invariant::Kept,
            format!("the journal holds an entry nobody sent: {start:?}"),
        );
    }
}

/// Set up the run's machine and telemetry, as a system drawn from the seed.
fn start_run() -> io::Result<System> {
    switchy_time::simulator::set_step_multiplier(1);
    sim_support::watch_run();
    let system =
        [System::Linux, System::MacOs, System::Windows][usize::try_from(draw(3)).unwrap_or(0)];
    sockets::set_personality(match system {
        System::MacOs => sockets::Personality::MacOs,
        System::Linux | System::Windows => sockets::Personality::Linux,
    });
    sockets::set_buffer(1 << (4 + draw(12)));
    if one_in(2) {
        sockets::set_faults(sockets::Faults {
            short_read: 0.2,
            short_write: 0.2,
            accept: if one_in(2) { 0.1 } else { 0.0 },
        });
    }
    host::prepare_machine()?;
    playbooks::install()?;
    switchy_pty::simulator::register_program("sh", panes::shell);
    switchy_pty::simulator::register_program("git", tabs::git);
    switchy_pty::simulator::register_program("hostname", tabs::hostname);
    Ok(system)
}

/// Kill the server (or, when it has panes, sometimes ask it to stop) and start another, `crashes`
/// times.
async fn operate(machine: &Machine, mut server: Process, crashes: u64) -> Option<Process> {
    for _ in 0..crashes {
        if machine.with_panes && one_in(2) {
            tabs::progress(machine).await;
        }
        let pause = draw(200);
        switchy_async::time::sleep(Duration::from_millis(pause)).await;
        // Taken from a draw there is, so that recorded seeds keep their runs.
        if machine.with_panes && pause.is_multiple_of(3) {
            outlast_debounce(machine).await;
        }
        check_up(machine, &server);
        if machine.with_panes && one_in(3) {
            let downs = machine.downs.load(Ordering::SeqCst);
            machine.goes_down();
            sim_support::event("server", "asked to stop", bmux_simvar_tui::Tone::Info);
            checked(Invariant::Stops);
            match server.stop().await {
                Ok(()) => {
                    machine.panes.keep(machine.panes.seen(downs));
                    machine.tabs.keep(machine.tabs.seen(downs));
                    machine.recordings.stopped();
                }
                // It says so, and keeps what tells what is left.
                Err(_) if machine.playbooks.may_leave_a_mess(downs) => {}
                Err(error) => machine.fail(Invariant::Stops, error),
            }
            server = start(machine).await?;
            panes::check_kept(machine).await;
            tabs::check_kept(machine).await;
            recordings::check_kept(machine).await;
            continue;
        }
        machine.goes_down();
        let power = one_in(3);
        sim_support::event(
            "server",
            if power { "power cut" } else { "killed" },
            bmux_simvar_tui::Tone::Info,
        );
        server.crash();
        if power {
            playbooks::lose_power(machine).await;
            if let Err(error) = host::cut_power() {
                machine.fail(Invariant::StaysUp, format!("the machine: {error}"));
            }
        }
        if one_in(2) {
            switchy_async::time::sleep(Duration::from_millis(draw(100))).await;
        }
        server = start(machine).await?;
        panes::check_kept(machine).await;
        tabs::check_kept(machine).await;
        recordings::check_kept(machine).await;
    }
    Some(server)
}

/// Give the server the time in which it saves a change by itself, asked by nobody: whatever ends
/// it then, what clients saw before is kept.
async fn outlast_debounce(machine: &Machine) {
    let downs = machine.downs.load(Ordering::SeqCst);
    let (panes, tabs) = (machine.panes.seen(downs), machine.tabs.seen(downs));
    switchy_async::time::sleep(panes::SAVED_WITHIN).await;
    machine.panes.keep(panes);
    machine.tabs.keep(tabs);
}

fn check_up(machine: &Machine, server: &Process) {
    checked(Invariant::StaysUp);
    if !server.is_running() {
        machine.fail(Invariant::StaysUp, "the server ended by itself");
    }
}

/// Start a server; its failure is a violation.
async fn start(machine: &Machine) -> Option<Process> {
    match Process::start(&machine.endpoint, machine.with_panes).await {
        Ok(server) => {
            machine.up.store(true, Ordering::SeqCst);
            Some(server)
        }
        Err(error) => {
            machine.fail(
                Invariant::StaysUp,
                format!("the server did not start: {error}"),
            );
            None
        }
    }
}

/// Stop the server while a client is connected: invariant 6.
async fn stop(machine: &Machine, server: Process) {
    let mut watching = connect(machine, "watching").await;
    checked(Invariant::Stops);
    let downs = machine.downs.load(Ordering::SeqCst);
    machine.goes_down();
    if let Err(error) = server.stop().await
        && !machine.playbooks.may_leave_a_mess(downs)
    {
        machine.fail(Invariant::Stops, error);
    }
    if let Some(watching) = &mut watching
        && watching.client.ping().await.is_ok()
    {
        machine.fail(Invariant::Stops, "a stopped server answered");
    }
}

/// Invariant 7: let every thread end with the run.
async fn drain_threads(machine: &Machine) {
    checked(Invariant::ThreadsEnd);
    let deadline = switchy_time::Instant::now() + SETTLE;
    while switchy_thread::simulator::try_scheduler().is_some_and(|s| s.others_alive()) {
        if deadline.remaining().is_zero() {
            machine.fail(Invariant::ThreadsEnd, "threads still run at the end");
            return;
        }
        switchy_async::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Read the journal through a client, stop the server, and read what it left.
async fn finish(machine: &Machine, server: host::Process, sent: &[Vec<Sent>]) {
    check_up(machine, &server);
    // What a client is told the journal holds is what it holds.
    if let Some(mut reader) = connect(machine, "reader").await {
        match reader
            .client
            .invoke_service_raw(
                CAPABILITY,
                InvokeServiceKind::Query,
                INTERFACE,
                READ,
                Vec::new(),
            )
            .await
        {
            Ok(kept) => check_journal(machine, &kept, sent),
            Err(error) => machine.fail(
                Invariant::Kept,
                format!("the journal could not be read: {error:?}"),
            ),
        }
    }
    stop(machine, server).await;
    check_journal(machine, &host::read(), sent);
}

/// One run's workload.
///
/// # Errors
///
/// * Every invariant violated, one line each
pub async fn run_workload() -> Result<(), Vec<String>> {
    let system = start_run().map_err(|error| vec![format!("the machine: {error}")])?;
    let machine = Arc::new(Machine {
        endpoint: host::endpoint(system == System::Windows),
        downs: AtomicU64::new(0),
        up: AtomicBool::new(false),
        identity: Mutex::new(None),
        panes: panes::Panes::default(),
        tabs: tabs::Tabs::default(),
        recordings: recordings::Recordings::default(),
        playbooks: Arc::default(),
        with_panes: draws_panes(),
        violations: Mutex::new(Vec::new()),
    });
    for (name, program) in [
        ("bmux", playbooks::bmux as fn(&mut _, &_) -> i32),
        (playbooks::WATCH, playbooks::watch),
    ] {
        let playbooks = Arc::clone(&machine.playbooks);
        switchy_pty::simulator::register_program(name, move |process| program(process, &playbooks));
    }
    let clients = 1 + draw(4);
    let crashes = draw(4);
    sim_support::shape(vec![
        format!("system:{}", format!("{system:?}").to_lowercase()),
        format!("clients:{clients}"),
        format!("crashes:{crashes}"),
        format!("panes:{}", machine.with_panes),
    ]);
    if let Some(server) = start(&machine).await {
        let working: Vec<_> = (0..clients)
            .map(|id| {
                let entries = 1 + draw(12);
                switchy_async::task::spawn(client(Arc::clone(&machine), id, entries))
            })
            .collect();
        let typing: Vec<_> = (0..if machine.with_panes { 2 } else { 0 })
            .map(|id| {
                let lines = 1 + draw(6);
                switchy_async::task::spawn(panes::client(Arc::clone(&machine), id, lines))
            })
            .collect();
        let arranging = machine
            .with_panes
            .then(|| switchy_async::task::spawn(tabs::client(Arc::clone(&machine), 1 + draw(8))));
        let recording = machine.with_panes.then(|| {
            let count = 1 + draw_from("server_recordings", 4);
            switchy_async::task::spawn(recordings::client(Arc::clone(&machine), count))
        });
        let playing = machine.with_panes.then(|| {
            let count = 1 + draw_from("server_playbooks", 3);
            switchy_async::task::spawn(playbooks::client(Arc::clone(&machine), count))
        });
        let server = operate(&machine, server, crashes).await;
        if let Some(playing) = playing
            && let Err(error) = playing.await
        {
            machine.fail(Invariant::Played, format!("a client died: {error}"));
        }
        if let Some(recording) = recording
            && let Err(error) = recording.await
        {
            machine.fail(Invariant::Recorded, format!("a client died: {error}"));
        }
        if let Some(arranging) = arranging
            && let Err(error) = arranging.await
        {
            machine.fail(Invariant::Arranged, format!("a client died: {error}"));
        }
        for typing in typing {
            if let Err(error) = typing.await {
                machine.fail(Invariant::Echoed, format!("a client died: {error}"));
            }
        }
        let mut sent = Vec::new();
        for working in working {
            match working.await {
                Ok(entries) => sent.push(entries),
                Err(error) => machine.fail(Invariant::Kept, format!("a client died: {error}")),
            }
        }
        if let Some(server) = server {
            finish(&machine, server, &sent).await;
        }
    }
    playbooks::check_gone(&machine).await;
    drain_threads(&machine).await;
    sim_support::finish_run();
    let violations = std::mem::take(
        &mut *machine
            .violations
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
    );
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

#[cfg(test)]
mod tests {
    use sim_support::invariants::Invariant as _;

    use super::Invariant;

    #[test]
    fn the_documentation_lists_every_invariant_in_order() {
        let docs = include_str!("lib.rs");
        for invariant in Invariant::ALL {
            if let Some(number) = invariant.number() {
                assert!(docs.contains(&format!("//! {number}. ")), "{invariant:?}");
            }
        }
    }
}
