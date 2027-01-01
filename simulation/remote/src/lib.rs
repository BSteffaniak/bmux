//! Deterministic simulation of bmux's remote access.
//!
//! Each simvar run has a host machine, `desktop`, whose real server has the real permissions and
//! connections plugins, and one to three device machines. Their owner pairs each device with the
//! host, changes what it may do, revokes it and pairs it again, while the device calls the host's
//! server; the host is killed, or loses power, and starts again. The machines reach each other
//! over a simulated network with latency and loss, directly or through the two relays bmux uses,
//! while links and relays fail and come back. The seed decides every interleaving and fault.
//!
//! `tests/conformance.rs` checks bmux's QUIC layer on that network by itself, and
//! `tests/trust.rs` what a host remembers about its devices through crashes at every operation.
//!
//! Invariants checked:
//!
//! 1. A host that once let devices in does after every restart, under the same key.
//! 2. A device its host said is paired stays so, in the role it was last given, until revoked.
//! 3. A device that is not paired, or was revoked, is never served again, on connections it
//!    already had included.
//! 4. A view-only device changes nothing.
//! 5. An answer is the answer to its own call.
//! 6. Once every fault is over, each paired device is served and any other is told why not.
//! 7. A host asked to stop does.
//! 8. Every simulated thread ends with the run.
//! 9. A command runs once at most, and only for a device that may.
//! 10. A device that sees a command end has all it wrote and its code; of one it lost, the host
//!     can tell what became.
//! 11. A command does not outlive the connection it was run on.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod commands;
mod device;
mod host;
pub mod program;

use std::{io, time::Duration};

use bmux_connections_plugin_api::{
    hosting_admin_state, hosting_commands,
    hosting_types::{DeviceRole, DeviceState, PairingEventKind},
};
use bmux_remote_transport::command::{Ending, Stop, Why};
use bmux_remote_transport::{link::PairingLink, transport::manager::HostRoute, trust::Role};
use commands::{Learned, Leave, Ledger};
use device::{CallError, Device};
use host::{Host, Notes, OwnerError};
use program::{Program, SETTLE};
use sim_support::invariants::{checked, violated};
use simvar::{Sim, SimBootstrap, SimConfig};
use switchy_network::LinkPolicy;
use switchy_p2p::simulator::{DEFAULT_RELAY, SimRelay};
/// Linked for its `getrandom` backend (see the manifest).
use switchy_random as _;
use switchy_thread::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicBool, Ordering},
};
use switchy_uuid::Uuid;

/// bmux's own relay (`BMUX_RELAYS`).
const BMUX_RELAY: &str = "use1.relay.bmux.io";
const RELAYS: [&str; 2] = [DEFAULT_RELAY, BMUX_RELAY];
const DEVICES: [&str; 3] = ["laptop", "phone", "tablet"];
/// How often a device runs its last command again where the host's system refuses to start
/// processes, which it does for one in ten or so.
const MOST_STARTS: usize = 30;

/// The invariants a run checks (see the crate documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Invariant {
    /// 1.
    StillHosts,
    /// 2.
    StaysPaired,
    /// 3.
    ShutOut,
    /// 4.
    ViewOnly,
    /// 5.
    OwnAnswer,
    /// 6.
    Recovers,
    /// 7.
    Stops,
    /// 8.
    ThreadsEnd,
    /// 9.
    RunsOnce,
    /// 10.
    ToldTheEnd,
    /// 11.
    CommandsEnd,
}

impl sim_support::invariants::Invariant for Invariant {
    const ALL: &'static [Self] = &[
        Self::StillHosts,
        Self::StaysPaired,
        Self::ShutOut,
        Self::ViewOnly,
        Self::OwnAnswer,
        Self::Recovers,
        Self::Stops,
        Self::ThreadsEnd,
        Self::RunsOnce,
        Self::ToldTheEnd,
        Self::CommandsEnd,
    ];

    fn statement(self) -> &'static str {
        match self {
            Self::StillHosts => "a host lets devices in after every restart, under the same key",
            Self::StaysPaired => "a paired device stays so, in its role, until it is revoked",
            Self::ShutOut => "a device that is not paired is never served",
            Self::ViewOnly => "a view-only device changes nothing",
            Self::OwnAnswer => "an answer is the answer to its own call",
            Self::Recovers => "once faults end, paired devices are served and others told why not",
            Self::Stops => "a host asked to stop does",
            Self::ThreadsEnd => "every simulated thread ends with the run",
            Self::RunsOnce => "a command runs once at most, for a device that may",
            Self::ToldTheEnd => "a command's end is told whole, or the host knows it",
            Self::CommandsEnd => "a command does not outlive its connection",
        }
    }

    fn numbered(self) -> bool {
        true
    }
}

/// The simvar bootstrap: one client per run drives the workload.
#[derive(Debug, Default, Clone, Copy)]
pub struct RemoteBootstrap;

impl SimBootstrap for RemoteBootstrap {
    fn build_sim(&self, mut config: SimConfig) -> SimConfig {
        config.duration = Duration::from_hours(24);
        config
    }

    fn on_start(&self, sim: &mut impl Sim) {
        sim.client("remote-workload", async move {
            // A program too, so the machines get all of the run's own executor.
            let people = Program::on("people");
            let ended = people.run(run_workload()).await;
            people.end();
            let result = ended.unwrap_or_else(|error| Err(vec![format!("the workload {error}")]));
            result.map_err(|violations| {
                Box::new(io::Error::other(violations.join("\n")))
                    as Box<dyn std::error::Error + Send>
            })
        });
    }
}

fn draw(bound: u64) -> u64 {
    switchy_simulation::stream("remote_workload")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(bound.max(1))
}

/// Whether something that happens one time in `n` happens now.
fn one_in(n: u64) -> bool {
    draw(n) == 0
}

/// Print bmux's own logs too, when `REMOTE_SIM_LOG` holds a filter for them (`debug`, or
/// `bmux_server=debug,switchy_connect=trace`).
pub fn print_logs() {
    // simulation-safe: an input from the host, read before any run
    let Ok(filter) = std::env::var("REMOTE_SIM_LOG") else {
        return;
    };
    let layer = switchy_log::fmt::FmtLayer::new(switchy_log::fmt::Stderr);
    let _ = switchy_log::set_global_default(switchy_log::registry::Registry::new(
        switchy_log::filter::Filter::new(&filter),
        vec![Box::new(layer)],
    ));
}

/// Put what happens on the run's timeline, and print it when `REMOTE_SIM_LOG` is set.
fn log(who: &str, what: impl std::fmt::Display) {
    // simulation-safe: an input from the host, which only prints
    if std::env::var_os("REMOTE_SIM_LOG").is_some() {
        sim_support::note!("{:>12?} {who}: {what}", switchy_time::now());
    }
    sim_support::event(who, what.to_string(), bmux_simvar_tui::Tone::Neutral);
}

async fn pause(at_most: u64) {
    switchy_async::time::sleep(Duration::from_millis(draw(at_most))).await;
}

/// What the owner and the devices share.
struct World {
    /// The host's server, while it runs.
    host: Mutex<Option<Host>>,
    /// The key it hosts under, once it has.
    host_key: Mutex<Option<String>>,
    notes: Notes,
    /// The commands that ran on the host.
    commands: Ledger,
    /// Notes whose calls were not allowed when they were sent.
    forbidden: Mutex<Vec<(Invariant, Vec<u8>)>>,
    /// The owner pairs one device at a time.
    pairing: switchy_async::sync::Mutex<()>,
    /// Whether faults may still come.
    faulty: AtomicBool,
    violations: Mutex<Vec<String>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl World {
    fn fail(&self, invariant: Invariant, what: impl std::fmt::Display) {
        lock(&self.violations).push(violated(invariant, what));
    }

    /// Ask the host's owner for something, once a server runs.
    async fn owner<T, F>(
        &self,
        ask: impl FnOnce(hosting_commands::v1::Client, hosting_admin_state::v1::Client) -> F,
    ) -> Result<T, OwnerError>
    where
        T: Send + 'static,
        F: Future<Output = bmux_plugin_sdk::author::Result<T>> + Send + 'static,
    {
        let deadline = switchy_time::Instant::now() + SETTLE;
        loop {
            let running = lock(&self.host).clone();
            if let Some(host) = running {
                return host.owner(ask).await;
            }
            if deadline.remaining().is_zero() {
                return Err(OwnerError::Failed("no server ever ran".to_owned()));
            }
            switchy_async::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Start the host's server; its failure is a violation.
    async fn start_host(&self) {
        checked(Invariant::StillHosts);
        let host = match Host::start(&self.notes).await {
            Ok(host) => host,
            Err(error) => {
                self.fail(
                    Invariant::StillHosts,
                    format!("the server did not start: {error}"),
                );
                return;
            }
        };
        let first = lock(&self.host_key).is_none();
        let status = host
            .owner(move |commands, _| async move {
                if first {
                    // `bmux remote enable`, once: the choice outlives the server.
                    commands.set_enabled(true).await?;
                }
                commands.begin_pairing(DeviceRole::ViewOnly, None, 60).await
            })
            .await;
        match status {
            Ok(session) => {
                match PairingLink::decode(&session.link) {
                    Ok(link) => {
                        let key = link.host_key.to_string();
                        let known = lock(&self.host_key).get_or_insert(key.clone()).clone();
                        if known != key {
                            self.fail(
                                Invariant::StillHosts,
                                format!("the host was {known}, and is {key} now"),
                            );
                        }
                    }
                    Err(error) => self.fail(Invariant::StillHosts, format!("{error:#}")),
                }
                let _ = host
                    .owner(move |commands, _| async move {
                        commands.end_pairing(session.session_id).await
                    })
                    .await;
            }
            Err(error) => self.fail(
                Invariant::StillHosts,
                format!("the host does not let devices in: {error:?}"),
            ),
        }
        *lock(&self.host) = Some(host);
    }
}

/// What the host last said a device may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// It never was paired, or its pairing did not finish.
    Unpaired,
    Paired(DeviceRole),
    Revoked,
    /// The host ended in the middle of changing it.
    Unsure,
}

/// A device and its owner, who uses the host too.
struct Person {
    world: Arc<World>,
    device: Device,
    standing: Standing,
    /// How it reaches the host, and as whom, once it paired.
    route: Option<HostRoute>,
    principal: Uuid,
    calls: u64,
    /// Commands whose end it was not told.
    lost: Vec<String>,
}

/// Whether the host's system could not start the command's processes, which a run whose terminals
/// have faults (`SIMULATOR_PTY_FAULTS`) makes happen. Only the simulated kernel says this, so
/// nothing else is excused.
fn no_process(learned: &Learned) -> bool {
    matches!(learned, Learned::Refused(refused) if refused.why == Why::NotStarted
        && refused.message.contains("simulated fault: cannot start another process"))
}

const fn transport_role(role: DeviceRole) -> Role {
    match role {
        DeviceRole::Full => Role::Full,
        DeviceRole::ViewOnly => Role::ViewOnly,
    }
}

fn draw_role() -> DeviceRole {
    if one_in(3) {
        DeviceRole::ViewOnly
    } else {
        DeviceRole::Full
    }
}

impl Person {
    fn log(&self, what: impl std::fmt::Display) {
        log(&self.device.node, what);
    }

    /// One thing its owner does, or it does.
    async fn act(&mut self) {
        if self.standing == Standing::Unsure {
            self.resolve().await;
        }
        match (self.standing, draw(10)) {
            (Standing::Paired(_), 0) => self.revoke().await,
            (Standing::Paired(_), 1) => self.change_role().await,
            (Standing::Paired(_), 2) => {
                self.log("restarts");
                self.device.restart();
            }
            (Standing::Paired(_), 3) => self.device.disconnect(),
            (Standing::Unpaired | Standing::Revoked, 0..6) => self.pair().await,
            (_, 4 | 5) if self.route.is_some() => self.command().await,
            _ if self.route.is_some() => {
                let _ = self.call(one_in(2)).await;
            }
            _ => {}
        }
        pause(400).await;
    }

    /// Learn from the host what it holds of this device: invariant 2 for one that was sure.
    async fn resolve(&mut self) {
        let key = self.device.key();
        while let Err(error) = {
            let key = key.clone();
            self.world
                .owner(move |_, state| async move {
                    Ok(state
                        .list_devices()
                        .await?
                        .into_iter()
                        .find(|device| device.device_key == key))
                })
                .await
                .map(|found| {
                    let held =
                        found
                            .as_ref()
                            .map_or(Standing::Unpaired, |device| match device.state {
                                DeviceState::Active => Standing::Paired(device.role),
                                DeviceState::Pending => Standing::Unpaired,
                                DeviceState::Revoked => Standing::Revoked,
                            });
                    if let Some(device) = found {
                        self.principal = device.principal;
                    }
                    if self.standing == Standing::Unsure {
                        self.standing = held;
                    } else {
                        checked(Invariant::StaysPaired);
                        if self.standing != held {
                            self.world.fail(
                                Invariant::StaysPaired,
                                format!(
                                    "{} was {:?}, and the host has it as {held:?}",
                                    self.device.node, self.standing
                                ),
                            );
                            self.standing = held;
                        }
                    }
                })
        } {
            if let OwnerError::Failed(error) = error {
                self.world.fail(
                    Invariant::StaysPaired,
                    format!("the host could not list its devices: {error}"),
                );
                return;
            }
            // The server ended first: ask the next one.
        }
    }

    async fn pair(&mut self) {
        let world = Arc::clone(&self.world);
        let _alone = world.pairing.lock().await;
        let (role, approve) = (draw_role(), !one_in(4));
        self.log(format!("pairs as {role:?} (approved: {approve})"));
        let name = self.device.node.clone();
        let Ok(session) =
            world
                .owner(move |commands, _| async move {
                    commands.begin_pairing(role, Some(name), 60).await
                })
                .await
        else {
            return;
        };
        let link = match PairingLink::decode(&session.link) {
            Ok(link) => link,
            Err(error) => {
                world.fail(
                    Invariant::Recovers,
                    format!("a link is unusable: {error:#}"),
                );
                return;
            }
        };
        let route = HostRoute {
            host_key: link.host_key,
            addrs: link.addrs.clone(),
            relay: link.relay.clone(),
        };
        let (key, id) = (self.device.key(), session.session_id.clone());
        let before = self.standing;
        let deciding = world.owner(move |commands, _| async move {
            // The owner looks at the request, and decides it.
            for _ in 0..20 {
                let event = commands.next_pairing_event(id.clone(), 5_000).await?;
                match event.kind {
                    PairingEventKind::Request if event.device_key.as_deref() == Some(&key) => {
                        let request = event.request_id.unwrap_or_default();
                        return commands
                            .decide_pairing(id, request, approve)
                            .await
                            .map(Some);
                    }
                    PairingEventKind::Ended => return Ok(None),
                    _ => {}
                }
            }
            Ok(None)
        });
        let (decided, paired) =
            switchy_async::join!(deciding, self.device.pair(link, transport_role(role)));
        match decided {
            Ok(Some(Some(device))) => {
                self.standing = Standing::Paired(device.role);
                self.principal = device.principal;
                self.route = Some(route);
            }
            // Rejected, or it never asked.
            Ok(Some(None) | None) => {
                if paired.is_ok() {
                    world.fail(
                        Invariant::ShutOut,
                        format!(
                            "{} was told it is paired; its owner refused",
                            self.device.node
                        ),
                    );
                }
                // It may still try.
                self.route.get_or_insert(route);
            }
            Err(_) => {
                self.standing = Standing::Unsure;
                self.route.get_or_insert(route);
            }
        }
        if let (Ok(paired), Standing::Unsure) = (&paired, self.standing) {
            // The device was told, so it is.
            self.standing = Standing::Paired(match paired.role {
                Role::Full => DeviceRole::Full,
                Role::ViewOnly => DeviceRole::ViewOnly,
            });
            self.principal = paired.principal;
        }
        self.log(format!(
            "was {before:?}, is {:?} (it was told: {:?})",
            self.standing,
            paired.map(|paired| paired.role)
        ));
        // Its owner is done with this link.
        let id = session.session_id;
        let _ = world
            .owner(move |commands, _| async move { commands.end_pairing(id).await })
            .await;
    }

    async fn revoke(&mut self) {
        let key = self.device.key();
        let revoked = self
            .world
            .owner(move |commands, _| async move { commands.revoke_device(key).await })
            .await;
        self.standing = if revoked.is_ok() {
            Standing::Revoked
        } else {
            Standing::Unsure
        };
        self.log(format!("is revoked: {:?}", self.standing));
    }

    async fn change_role(&mut self) {
        let (key, role) = (self.device.key(), draw_role());
        let changed = self
            .world
            .owner(move |commands, _| async move { commands.set_device_role(key, role).await })
            .await;
        self.standing = if changed.is_ok() {
            Standing::Paired(role)
        } else {
            Standing::Unsure
        };
        self.log(format!("is given {role:?}: {:?}", self.standing));
    }

    /// Call the host, and check what came of it against what the device may do.
    async fn call(&mut self, write: bool) -> Result<(), CallError> {
        let Some(route) = self.route.clone() else {
            return Err(CallError::Failed("no route".to_owned()));
        };
        self.calls += 1;
        self.log(format!("calls ({})", self.calls));
        let note = format!("{}:{}", self.device.node, self.calls).into_bytes();
        let barred = match self.standing {
            Standing::Unpaired | Standing::Revoked => Some(Invariant::ShutOut),
            Standing::Paired(DeviceRole::ViewOnly) if write => Some(Invariant::ViewOnly),
            Standing::Paired(_) | Standing::Unsure => None,
        };
        if let Some(invariant) = barred {
            checked(invariant);
            lock(&self.world.forbidden).push((invariant, note.clone()));
        }
        let answer = self
            .device
            .call(&route, self.principal, write, note.clone())
            .await;
        self.log(match &answer {
            Ok(_) => format!("call {} was answered", self.calls),
            Err(error) => format!("call {} was not: {error}", self.calls),
        });
        let name = &self.device.node;
        match (&answer, barred) {
            (Ok(_), Some(invariant)) => self.world.fail(
                invariant,
                format!(
                    "{name} was {:?}, and call {} was answered",
                    self.standing, self.calls
                ),
            ),
            (Ok(answer), None) => {
                checked(Invariant::OwnAnswer);
                if *answer != note {
                    self.world.fail(
                        Invariant::OwnAnswer,
                        format!("{name}'s call {} was answered with another's", self.calls),
                    );
                }
            }
            (Err(CallError::Refused { .. } | CallError::Denied), None)
                if self.standing != Standing::Unsure =>
            {
                self.world.fail(
                    Invariant::StaysPaired,
                    format!(
                        "{name} is {:?}, and was turned away: {answer:?}",
                        self.standing
                    ),
                );
            }
            _ => {}
        }
        answer.map(|_| ())
    }

    /// Run a command on the host, which it sometimes leaves, and check what came of it.
    async fn command(&mut self) {
        let leave = match draw(6) {
            0 => Leave::Goes,
            1 => Leave::Stops(Stop::Terminate),
            2 => Leave::Stops(Stop::Kill),
            _ => Leave::Stays,
        };
        let _ = self
            .run_command(leave, usize::try_from(draw(20)).unwrap_or(0))
            .await;
    }

    async fn run_command(&mut self, leave: Leave, lines: usize) -> Option<Learned> {
        let route = self.route.clone()?;
        self.calls += 1;
        let (name, id) = (
            self.device.node.clone(),
            format!("{}-{}", self.device.node, self.calls),
        );
        let code = i32::try_from(draw(200)).unwrap_or(0);
        let terminal = self.calls.is_multiple_of(3);
        self.log(format!(
            "runs {id}: {lines} lines, {code}, {leave:?}, terminal: {terminal}"
        ));
        let after = Duration::from_millis(draw(3_000));
        let learned = self
            .device
            .command(&route, &id, lines, code, terminal, (leave, after))
            .await;
        self.log(format!("learned of {id}: {learned}"));
        let work = self.world.commands.of(&id);
        checked(Invariant::RunsOnce);
        let may = matches!(
            self.standing,
            Standing::Paired(DeviceRole::Full) | Standing::Unsure
        );
        let refused = matches!(learned, Learned::Unreached(_) | Learned::Refused(_));
        if work.starts > usize::from(may && !refused) {
            self.world.fail(
                Invariant::RunsOnce,
                format!(
                    "{name} is {:?}, learned \"{learned}\", and it was {work:?}",
                    self.standing
                ),
            );
        }
        match &learned {
            Learned::Ended { ending, output } => {
                checked(Invariant::ToldTheEnd);
                let whole = commands::is_whole(output, &id, lines, terminal);
                let ended = *ending == Ending::Exited { code } && work.finished == Some(code);
                let stopped = matches!(leave, Leave::Stops(_)) && commands::is_stopped(*ending);
                let told = (whole && ended) || stopped;
                if !told {
                    self.world.fail(
                        Invariant::ToldTheEnd,
                        format!("{id} was told {ending:?} (whole: {whole}), and was {work:?}"),
                    );
                }
            }
            Learned::Lost(_) => self.lost.push(id),
            Learned::Unreached(_) | Learned::Refused(_) => {}
        }
        Some(learned)
    }

    /// Invariants 9 to 11 for a device whose host is reached again.
    async fn settle_commands(&mut self, route: &HostRoute) {
        let lost = std::mem::take(&mut self.lost);
        // One that is not paired is told nothing at all.
        let asks = matches!(self.standing, Standing::Paired(_));
        for id in lost.into_iter().filter(|_| asks) {
            checked(Invariant::ToldTheEnd);
            let deadline = switchy_time::Instant::now() + SETTLE;
            loop {
                let outcome = self.device.outcome(route, &id).await;
                let ended = outcome.as_ref().is_ok_and(|outcome| {
                    outcome
                        .as_ref()
                        .is_none_or(|outcome| outcome.ending.is_some())
                });
                if ended {
                    let work = self.world.commands.of(&id);
                    if let Some(wrong) = outcome
                        .ok()
                        .and_then(|outcome| commands::contradiction(&work, outcome.as_ref()))
                    {
                        self.world
                            .fail(Invariant::ToldTheEnd, format!("{id}: {wrong}"));
                    }
                    break;
                }
                if deadline.remaining().is_zero() {
                    self.world.fail(
                        Invariant::ToldTheEnd,
                        format!("{id} never ended for its device: {outcome:?}"),
                    );
                    break;
                }
                switchy_async::time::sleep(Duration::from_millis(500)).await;
            }
        }
        let mut learned = self.run_command(Leave::Stays, 3).await;
        // Where terminals have faults, those do not end with the others.
        for _ in 0..MOST_STARTS {
            if !learned.as_ref().is_some_and(no_process) {
                break;
            }
            learned = self.run_command(Leave::Stays, 3).await;
        }
        match (self.standing, learned) {
            (Standing::Paired(DeviceRole::Full), Some(Learned::Ended { .. }))
            | (Standing::Revoked | Standing::Unpaired, Some(Learned::Unreached(_))) => {}
            (Standing::Paired(DeviceRole::ViewOnly), Some(Learned::Refused(refused)))
                if refused.why == Why::NotAllowed => {}
            (standing, learned) => self.world.fail(
                Invariant::Recovers,
                format!(
                    "{} is {standing:?}, and its command was {learned:?}",
                    self.device.node
                ),
            ),
        }
    }

    /// Invariant 6, with every machine and link working.
    async fn settle(&mut self) {
        // What its host has of it is what it said: invariant 2.
        self.resolve().await;
        if self.route.is_none() {
            return;
        }
        checked(Invariant::Recovers);
        let deadline = switchy_time::Instant::now() + SETTLE;
        loop {
            let answer = self.call(false).await;
            let settled = match self.standing {
                Standing::Paired(_) => answer.is_ok(),
                Standing::Revoked => {
                    matches!(answer, Err(CallError::Refused { revoked: true, .. }))
                }
                Standing::Unpaired => {
                    matches!(answer, Err(CallError::Refused { revoked: false, .. }))
                }
                Standing::Unsure => false,
            };
            if settled {
                break;
            }
            if deadline.remaining().is_zero() {
                self.world.fail(
                    Invariant::Recovers,
                    format!(
                        "{} is {:?}, and still gets {answer:?}",
                        self.device.node, self.standing
                    ),
                );
                return;
            }
            switchy_async::time::sleep(Duration::from_millis(500)).await;
        }
        // Its role holds for what it may change too.
        let answer = self.call(true).await;
        if self.standing == Standing::Paired(DeviceRole::ViewOnly)
            && !matches!(answer, Err(CallError::Denied))
        {
            self.world.fail(
                Invariant::ViewOnly,
                format!(
                    "{} was not told it may not write: {answer:?}",
                    self.device.node
                ),
            );
        }
        if self.standing == Standing::Paired(DeviceRole::Full) && answer.is_err() {
            self.world.fail(
                Invariant::Recovers,
                format!("{} may write, and got {answer:?}", self.device.node),
            );
        }
        if let Some(route) = self.route.clone() {
            self.settle_commands(&route).await;
        }
    }
}

/// Kill the host `crashes` times, sometimes with its machine's power, and start it again.
async fn operate(world: Arc<World>, crashes: u64) {
    for _ in 0..crashes {
        pause(6_000).await;
        let host = lock(&world.host).take();
        let Some(host) = host else { return };
        let power = one_in(2);
        log(host::NODE, if power { "power cut" } else { "killed" });
        if let Err(error) = host.crash(power) {
            world.fail(Invariant::StillHosts, format!("the machine: {error}"));
        }
        pause(1_000).await;
        world.start_host().await;
        log(host::NODE, "started");
    }
}

/// The relays, while they serve.
type Relays = Vec<Option<SimRelay>>;

fn start_relay(node: &str) -> Option<SimRelay> {
    SimRelay::spawn(node, None).ok()
}

/// Break links and relays while the devices work, then mend everything.
async fn weather(world: Arc<World>, devices: usize) -> Relays {
    let mut relays: Relays = RELAYS.iter().map(|node| start_relay(node)).collect();
    while world.faulty.load(Ordering::SeqCst) {
        let device = DEVICES[usize::try_from(draw(devices as u64)).unwrap_or(0)];
        let relay = usize::try_from(draw(RELAYS.len() as u64)).unwrap_or(0);
        let kind = draw(8);
        log(
            "weather",
            format!("{kind} for {device} or {}", RELAYS[relay]),
        );
        match kind {
            0 | 1 => switchy_network::partition([device], [host::NODE]),
            2 => switchy_network::partition_one_way([device], [host::NODE]),
            3 => switchy_network::partition([device], [RELAYS[relay]]),
            4 => {
                if relays[relay].take().is_some() {
                    switchy_network::node_down(RELAYS[relay]);
                } else {
                    switchy_network::node_up(RELAYS[relay]);
                    relays[relay] = start_relay(RELAYS[relay]);
                }
            }
            _ => switchy_network::heal(),
        }
        pause(4_000).await;
    }
    switchy_network::heal();
    for (relay, node) in relays.iter_mut().zip(RELAYS) {
        if relay.is_none() {
            switchy_network::node_up(node);
            *relay = start_relay(node);
        }
    }
    relays
}

/// Set up the run's network and machines.
fn start_run() -> io::Result<()> {
    switchy_time::simulator::set_step_multiplier(1);
    sim_support::watch_run();
    switchy_network::set_default_policy(LinkPolicy {
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(2 + draw(80)),
        loss: [0.0, 0.01, 0.05][usize::try_from(draw(3)).unwrap_or(0)],
        duplicate: if one_in(3) { 0.02 } else { 0.0 },
        reorder: one_in(2),
    });
    host::prepare_machine()
}

/// Invariant 8: let every thread end with the run.
async fn drain_threads(world: &World) {
    checked(Invariant::ThreadsEnd);
    let deadline = switchy_time::Instant::now() + SETTLE;
    while switchy_thread::simulator::try_scheduler().is_some_and(|s| s.others_alive()) {
        if deadline.remaining().is_zero() {
            world.fail(Invariant::ThreadsEnd, "threads still run at the end");
            return;
        }
        switchy_async::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Invariant 11, once every device had time to notice what it lost.
async fn end_commands(world: &World) {
    checked(Invariant::CommandsEnd);
    let deadline = switchy_time::Instant::now() + SETTLE;
    loop {
        let running = commands::running();
        if running.is_empty() {
            return;
        }
        if deadline.remaining().is_zero() {
            world.fail(Invariant::CommandsEnd, format!("{running:?} still run"));
            return;
        }
        switchy_async::time::sleep(Duration::from_millis(100)).await;
    }
}

/// One run's workload.
///
/// # Errors
///
/// * Every invariant violated, one line each
pub async fn run_workload() -> Result<(), Vec<String>> {
    start_run().map_err(|error| vec![format!("the machine: {error}")])?;
    let world = Arc::new(World {
        host: Mutex::new(None),
        host_key: Mutex::new(None),
        notes: Notes::default(),
        commands: Ledger::default(),
        forbidden: Mutex::new(Vec::new()),
        pairing: switchy_async::sync::Mutex::new(()),
        faulty: AtomicBool::new(true),
        violations: Mutex::new(Vec::new()),
    });
    world.commands.install();
    let devices = 1 + usize::try_from(draw(3)).unwrap_or(0);
    let (crashes, stormy) = (draw(4), !one_in(4));
    sim_support::shape(vec![
        format!("devices:{devices}"),
        format!("crashes:{crashes}"),
        format!("stormy:{stormy}"),
    ]);
    let mut people = Vec::new();
    for node in &DEVICES[..devices] {
        people.push(Person {
            world: Arc::clone(&world),
            device: Device::new(node).map_err(|error| vec![error])?,
            standing: Standing::Unpaired,
            route: None,
            principal: Uuid::nil(),
            calls: 0,
            lost: Vec::new(),
        });
    }
    world.faulty.store(stormy, Ordering::SeqCst);
    let weather = switchy_async::task::spawn(weather(Arc::clone(&world), devices));
    world.start_host().await;
    if lock(&world.host).is_some() {
        let operating = switchy_async::task::spawn(operate(Arc::clone(&world), crashes));
        let working: Vec<_> = people
            .into_iter()
            .map(|mut person| {
                let actions = 3 + draw(12);
                switchy_async::task::spawn(async move {
                    for _ in 0..actions {
                        person.act().await;
                    }
                    person
                })
            })
            .collect();
        let mut people = Vec::new();
        for working in working {
            match working.await {
                Ok(person) => people.push(person),
                Err(error) => world.fail(Invariant::Recovers, format!("a device died: {error}")),
            }
        }
        if let Err(error) = operating.await {
            world.fail(Invariant::StillHosts, format!("the operator died: {error}"));
        }
        world.faulty.store(false, Ordering::SeqCst);
        let relays = weather.await;
        for person in &mut people {
            person.settle().await;
        }
        end_commands(&world).await;
        let forbidden = std::mem::take(&mut *lock(&world.forbidden));
        for (invariant, note) in forbidden {
            if lock(&world.notes).contains(&note) {
                world.fail(
                    invariant,
                    format!("note {} was written", String::from_utf8_lossy(&note)),
                );
            }
        }
        checked(Invariant::Stops);
        let host = lock(&world.host).take();
        if let Some(host) = host
            && let Err(error) = host.stop().await
        {
            world.fail(Invariant::Stops, error);
        }
        for person in &people {
            person.device.end();
        }
        drop(relays);
    }
    drain_threads(&world).await;
    sim_support::finish_run();
    let violations = std::mem::take(&mut *lock(&world.violations));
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
