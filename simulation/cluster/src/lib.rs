//! Deterministic simulation of a cluster of bmux hosts.
//!
//! Each simvar run has two to four machines, each with a disk of its own and a real server with
//! the real permissions, connections and cluster plugins. One founds a cluster with `bmux
//! cluster create`, and the others join it with the invites `bmux cluster invite` prints and
//! `bmux cluster join`. Meanwhile their owners change what the cluster controls and read it, on
//! any member, some leave and join again, machines are killed or lose power and start again, and
//! the links and relays between them fail and come back. In the end one may revoke another, while
//! a machine is killed. The seed decides every interleaving and fault.
//!
//! Invariants checked:
//!
//! 1. A change a member acknowledged is in every read that starts after it.
//! 2. Reads never go back: one that starts after another ended is of the same state or a later
//!    one.
//! 3. A revision is the same state on every member.
//! 4. A machine keeps its identity and its cluster through every restart.
//! 5. Once every fault is over, every machine can join, and every member serves and agrees.
//! 6. A machine that left the cluster is not served its state.
//! 7. A member that another revoked is out of the cluster on every other one, which go on
//!    without it, and is not served the cluster's state.
//! 8. A host asked to stop does.
//! 9. Every simulated thread ends with the run.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod machine;

use std::{collections::BTreeMap, io, time::Duration};

use bmux_cluster_plugin_api::{
    cluster_control_command_v2, cluster_control_state_v2, cluster_query,
    cluster_types::{
        ClusterMemberState, CommandId, ControlCommand, ControlCommandRequest, ControlCommandResult,
        ControlStateView, WorkspaceId,
    },
};
use machine::{AskError, Bmux};
use remote::program::{Program, SETTLE};
use sim_support::invariants::{checked, violated};
use simvar::{Sim, SimBootstrap, SimConfig};
use switchy_fs::simulator::Filesystem;
use switchy_network::LinkPolicy;
use switchy_p2p::simulator::{DEFAULT_RELAY, SimRelay};
/// Linked for its `getrandom` backend (see the manifest).
use switchy_random as _;
use switchy_thread::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use switchy_uuid::Uuid;

/// bmux's own relay (`BMUX_RELAYS`).
const BMUX_RELAY: &str = "use1.relay.bmux.io";
const RELAYS: [&str; 2] = [DEFAULT_RELAY, BMUX_RELAY];
const NODES: [&str; 4] = ["ash", "birch", "cedar", "dogwood"];
const CLUSTER_NAME: &str = "home";
/// How long an owner waits for one answer.
const ANSWER: Duration = Duration::from_secs(60);
/// How long an owner lets joining take: an invite lives ten minutes.
const JOINING: Duration = Duration::from_mins(11);

/// The invariants a run checks (see the crate documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Invariant {
    /// 1.
    AcknowledgedIsRead,
    /// 2.
    ReadsAdvance,
    /// 3.
    Agree,
    /// 4.
    KeepsIdentity,
    /// 5.
    Recovers,
    /// 6.
    LeftIsShutOut,
    /// 7.
    RevokedIsOut,
    /// 8.
    Stops,
    /// 9.
    ThreadsEnd,
}

impl sim_support::invariants::Invariant for Invariant {
    const ALL: &'static [Self] = &[
        Self::AcknowledgedIsRead,
        Self::ReadsAdvance,
        Self::Agree,
        Self::KeepsIdentity,
        Self::Recovers,
        Self::LeftIsShutOut,
        Self::RevokedIsOut,
        Self::Stops,
        Self::ThreadsEnd,
    ];

    fn statement(self) -> &'static str {
        match self {
            Self::AcknowledgedIsRead => "an acknowledged change is in every later read",
            Self::ReadsAdvance => "a read never goes back before one that ended",
            Self::Agree => "a revision is the same state on every member",
            Self::KeepsIdentity => "a machine keeps its identity and cluster through restarts",
            Self::Recovers => "once faults end, machines can join and members serve and agree",
            Self::LeftIsShutOut => "a machine that left is not served the cluster's state",
            Self::RevokedIsOut => "a revoked member is out of the cluster for every other one",
            Self::Stops => "a host asked to stop does",
            Self::ThreadsEnd => "every simulated thread ends with the run",
        }
    }

    fn numbered(self) -> bool {
        true
    }
}

/// The simvar bootstrap: one client per run drives the workload.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClusterBootstrap;

impl SimBootstrap for ClusterBootstrap {
    fn build_sim(&self, mut config: SimConfig) -> SimConfig {
        config.duration = Duration::from_hours(24);
        config
    }

    fn on_start(&self, sim: &mut impl Sim) {
        sim.client("cluster-workload", async move {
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
    switchy_simulation::stream("cluster_workload")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(bound.max(1))
}

fn pick(bound: usize) -> usize {
    usize::try_from(draw(bound as u64)).unwrap_or(0)
}

/// Whether something that happens one time in `n` happens now.
fn one_in(n: u64) -> bool {
    draw(n) == 0
}

/// Print bmux's own logs too, when `CLUSTER_SIM_LOG` holds a filter for them (`debug`, or
/// `bmux_cluster_plugin=debug`).
pub fn print_logs() {
    // simulation-safe: an input from the host, read before any run
    let Ok(filter) = std::env::var("CLUSTER_SIM_LOG") else {
        return;
    };
    let layer = switchy_log::fmt::FmtLayer::new(switchy_log::fmt::Stderr);
    let _ = switchy_log::set_global_default(switchy_log::registry::Registry::new(
        switchy_log::filter::Filter::new(&filter),
        vec![Box::new(layer)],
    ));
}

/// Put what happens on the run's timeline, and print it when `CLUSTER_SIM_LOG` is set.
fn log(who: &str, what: impl std::fmt::Display) {
    // simulation-safe: an input from the host, which only prints
    if std::env::var_os("CLUSTER_SIM_LOG").is_some() {
        eprintln!("{:>12?} {who}: {what}", switchy_time::now());
    }
    sim_support::event(who, what.to_string(), bmux_simvar_tui::Tone::Neutral);
}

async fn pause(at_most: u64) {
    switchy_async::time::sleep(Duration::from_millis(draw(at_most))).await;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Who a machine is, and in which cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    node_id: String,
    cluster_id: Option<String>,
}

/// One of the run's machines.
struct Machine {
    node: &'static str,
    disk: Arc<Filesystem>,
    running: Mutex<Option<Bmux>>,
    /// Who it last said it is.
    identity: Mutex<Option<Identity>>,
    /// Whether its owner saw it founding or joining the cluster succeed. One interrupted may
    /// have, or be half done: bmux says to join again.
    joined: AtomicBool,
    /// Whether its owner is having it leave: it may be out of the cluster already.
    leaving: AtomicBool,
}

/// What the owners share.
struct World {
    machines: Vec<Machine>,
    /// Workspaces whose creation, and last renaming, was acknowledged: their name.
    acknowledged: Mutex<BTreeMap<Uuid, String>>,
    /// The last revision a finished read or change was at.
    newest: AtomicU64,
    /// What each revision was, and who first said so.
    states: Mutex<BTreeMap<u64, (&'static str, String)>>,
    /// Machines join one at a time, as an owner adding them does.
    joining: switchy_async::sync::Mutex<()>,
    /// Whether faults may still come.
    faulty: AtomicBool,
    violations: Mutex<Vec<String>>,
}

/// What a revision holds, for comparison.
fn describe(view: &ControlStateView) -> String {
    let mut members: Vec<_> = view
        .members
        .iter()
        .map(|member| {
            format!(
                "{} {:?} {:?} {}",
                member.node_id, member.endpoint, member.state, member.credential_serial
            )
        })
        .collect();
    members.sort();
    let mut workspaces: Vec<_> = view
        .workspaces
        .iter()
        .map(|workspace| {
            format!(
                "{} {:?} {}",
                workspace.workspace_id.value, workspace.name, workspace.revision
            )
        })
        .collect();
    workspaces.sort();
    format!(
        "cluster {}; members: {}; workspaces: {}",
        view.cluster_id,
        members.join(", "),
        workspaces.join(", ")
    )
}

impl World {
    fn fail(&self, invariant: Invariant, what: impl std::fmt::Display) {
        lock(&self.violations).push(violated(invariant, what));
    }

    /// Start a machine's server, and check it is who it was: invariant 4.
    async fn start(&self, machine: &Machine) {
        checked(Invariant::KeepsIdentity);
        let bmux = match Bmux::start(machine.node, &machine.disk).await {
            Ok(bmux) => bmux,
            Err(error) => {
                self.fail(
                    Invariant::KeepsIdentity,
                    format!("{} did not start: {error}", machine.node),
                );
                return;
            }
        };
        match identity(&bmux).await {
            Ok(now) => {
                let mut known = lock(&machine.identity);
                // One that left is a new node, in no cluster.
                let left = now.cluster_id.is_none() && machine.leaving.load(Ordering::SeqCst);
                if let Some(before) = &*known
                    && !left
                    && (before.node_id != now.node_id
                        || before.cluster_id.is_some() && before.cluster_id != now.cluster_id)
                {
                    self.fail(
                        Invariant::KeepsIdentity,
                        format!("{} was {before:?}, and is {now:?}", machine.node),
                    );
                }
                *known = Some(now);
            }
            Err(error) => self.fail(
                Invariant::KeepsIdentity,
                format!("{} does not say who it is: {error}", machine.node),
            ),
        }
        *lock(&machine.running) = Some(bmux);
        log(machine.node, "started");
    }

    /// Note that `machine` is in a cluster, as it says.
    async fn note_identity(&self, machine: &Machine, bmux: &Bmux) -> bool {
        let Ok(now) = identity(bmux).await else {
            return false;
        };
        let joined = now.cluster_id.is_some();
        *lock(&machine.identity) = Some(now);
        joined
    }

    /// A linearizable read on `machine`: invariants 1 to 3.
    async fn read(&self, machine: &Machine) -> Result<ControlStateView, String> {
        let Some(bmux) = running(machine) else {
            return Err("it is down".to_owned());
        };
        let due = lock(&self.acknowledged).clone();
        let floor = self.newest.load(Ordering::SeqCst);
        let view = bmux
            .ask(
                ANSWER,
                |state: cluster_control_state_v2::v2::Client| async move {
                    state.read_linearizable().await
                },
            )
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("{error:?}"))?;
        checked(Invariant::ReadsAdvance);
        if view.revision < floor {
            self.fail(
                Invariant::ReadsAdvance,
                format!("{} read {} after {floor}", machine.node, view.revision),
            );
        }
        self.newest.fetch_max(view.revision, Ordering::SeqCst);
        for (id, name) in due {
            checked(Invariant::AcknowledgedIsRead);
            let held = view
                .workspaces
                .iter()
                .find(|workspace| workspace.workspace_id.value == id);
            // A name acknowledged since may have replaced the one that was due.
            let now = lock(&self.acknowledged).get(&id).cloned();
            if held.is_none_or(|held| held.name.as_ref() != Some(&name) && held.name != now) {
                self.fail(
                    Invariant::AcknowledgedIsRead,
                    format!(
                        "{} read {id} as {held:?} at {}; it was acknowledged as {name}",
                        machine.node, view.revision
                    ),
                );
            }
        }
        self.agree(machine.node, &view);
        Ok(view)
    }

    /// Invariant 3.
    fn agree(&self, node: &'static str, view: &ControlStateView) {
        checked(Invariant::Agree);
        let now = describe(view);
        let (first, held) = lock(&self.states)
            .entry(view.revision)
            .or_insert_with(|| (node, now.clone()))
            .clone();
        if held != now {
            self.fail(
                Invariant::Agree,
                format!(
                    "at revision {} {first} has {held}, and {node} {now}",
                    view.revision
                ),
            );
        }
    }

    /// Create a workspace on `machine`, asking again (as the same change) while whether it
    /// happened is unknown.
    async fn create(&self, machine: &Machine) {
        let id = new_id();
        let name = format!("{}-{}", machine.node, id.simple());
        let command = ControlCommand {
            schema_version: 1,
            principal_id: format!("principal:{}", machine.node),
            command_id: CommandId { value: new_id() },
            issued_at_unix_ms: u64::try_from(
                switchy_time::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            )
            .unwrap_or(u64::MAX),
            request: ControlCommandRequest::CreateWorkspace {
                workspace_id: WorkspaceId { value: id },
                name: Some(name.clone()),
            },
        };
        for _ in 0..4 {
            let Some(bmux) = running(machine) else {
                pause(2_000).await;
                continue;
            };
            let command = command.clone();
            let answer = bmux
                .ask(
                    ANSWER,
                    |control: cluster_control_command_v2::v2::Client| async move {
                        control.mutate(command).await
                    },
                )
                .await;
            log(machine.node, format!("creates {name}: {answer:?}"));
            match answer {
                Ok(Ok(response)) => {
                    match response.result {
                        ControlCommandResult::Accepted { .. } => {
                            lock(&self.acknowledged).insert(id, name);
                            self.newest
                                .fetch_max(response.control_revision, Ordering::SeqCst);
                        }
                        ControlCommandResult::Rejected { error } => self.fail(
                            Invariant::AcknowledgedIsRead,
                            format!("{name} is new, and was rejected: {error:?}"),
                        ),
                    }
                    return;
                }
                Ok(Err(_)) | Err(_) => pause(2_000).await,
            }
        }
    }

    /// Add `machine` to the cluster with an invite of `member`'s.
    async fn join(&self, machine: &Machine, member: &Machine) {
        let _alone = self.joining.lock().await;
        let (Some(joiner), Some(issuer)) = (running(machine), running(member)) else {
            return;
        };
        log(machine.node, format!("joins through {}", member.node));
        let inviting = issuer.command(JOINING, "cluster-invite", Vec::new());
        let redeeming = async {
            let deadline = switchy_time::Instant::now() + ANSWER;
            let invite = loop {
                if let Some(invite) = issuer.invite() {
                    break invite;
                }
                if deadline.remaining().is_zero() {
                    return Err(AskError::Failed("no invite was printed".to_owned()));
                }
                switchy_async::time::sleep(Duration::from_millis(50)).await;
            };
            let named = vec![invite, "--node-name".to_owned(), machine.node.to_owned()];
            joiner.command(JOINING, "cluster-join", named).await
        };
        let answer = {
            let mut inviting = Box::pin(inviting);
            let mut redeeming = Box::pin(redeeming);
            switchy_async::select! {
                redeemed = &mut redeeming => {
                    if redeemed.is_ok() {
                        let invited = inviting.await;
                        log(member.node, format!("invited {}: {invited:?}", machine.node));
                    }
                    redeemed
                }
                invited = &mut inviting => {
                    log(member.node, format!("invited {}: {invited:?}", machine.node));
                    redeeming.await
                }
            }
        };
        log(machine.node, format!("joined: {answer:?}"));
        if self.note_identity(machine, &joiner).await && answer.is_ok() {
            machine.joined.store(true, Ordering::SeqCst);
        }
    }
}

impl World {
    /// Have `machine` leave the cluster, asking again as its owner does while it fails.
    async fn leave(&self, machine: &Machine) {
        let _alone = self.joining.lock().await;
        machine.leaving.store(true, Ordering::SeqCst);
        for _ in 0..4 {
            let Some(bmux) = running(machine) else {
                pause(3_000).await;
                continue;
            };
            log(machine.node, "leaves");
            let left = bmux.command(ANSWER, "cluster-leave", Vec::new()).await;
            log(machine.node, format!("left: {left:?}"));
            // What it says of itself counts: the answer may have been lost.
            if let Ok(now) = identity(&bmux).await
                && now.cluster_id.is_none()
            {
                machine.joined.store(false, Ordering::SeqCst);
                *lock(&machine.identity) = Some(now);
                self.is_shut_out(machine, &bmux).await;
                machine.leaving.store(false, Ordering::SeqCst);
                return;
            }
            if left.is_ok() {
                self.fail(
                    Invariant::LeftIsShutOut,
                    format!("{} left, and says it is a member", machine.node),
                );
            }
            pause(3_000).await;
        }
    }

    /// Invariant 6.
    async fn is_shut_out(&self, machine: &Machine, bmux: &Bmux) {
        self.not_served(machine, bmux, Invariant::LeftIsShutOut, "left")
            .await;
    }

    /// `machine`, which `gone`, reads nothing of the cluster.
    async fn not_served(&self, machine: &Machine, bmux: &Bmux, invariant: Invariant, gone: &str) {
        checked(invariant);
        let read = bmux
            .ask(
                ANSWER,
                |state: cluster_control_state_v2::v2::Client| async move {
                    state.read_linearizable().await
                },
            )
            .await;
        if let Ok(Ok(view)) = read {
            self.fail(
                invariant,
                format!(
                    "{} {gone}, and read revision {}",
                    machine.node, view.revision
                ),
            );
        }
    }
}

fn new_id() -> Uuid {
    let mut bytes = [0_u8; 16];
    switchy_simulation::stream("cluster_workload")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .fill_bytes(&mut bytes);
    Uuid::from_random_bytes(bytes)
}

fn running(machine: &Machine) -> Option<Bmux> {
    lock(&machine.running).clone()
}

fn is_member(machine: &Machine) -> bool {
    machine.joined.load(Ordering::SeqCst)
}

async fn identity(bmux: &Bmux) -> Result<Identity, AskError> {
    bmux.ask(ANSWER, |query: cluster_query::v1::Client| async move {
        query.identity().await
    })
    .await
    .map(|identity| Identity {
        node_id: identity.node_id,
        cluster_id: identity.cluster_id,
    })
}

/// A machine's owner: `actions` things done on it.
async fn own(world: Arc<World>, index: usize, actions: u64) {
    let machine = &world.machines[index];
    for _ in 0..actions {
        if !is_member(machine) {
            let member = &world.machines[pick(world.machines.len())];
            if is_member(member) {
                world.join(machine, member).await;
            }
            pause(3_000).await;
            continue;
        }
        // The founder stays, as bmux has it do while there are other members. A leave that was
        // interrupted may have begun: its owner asks again.
        if machine.leaving.load(Ordering::SeqCst) || (index > 0 && one_in(10)) {
            world.leave(machine).await;
        } else if one_in(2) {
            world.create(machine).await;
        } else {
            let read = world.read(machine).await;
            log(
                machine.node,
                match read {
                    Ok(view) => format!("reads revision {}", view.revision),
                    Err(error) => format!("could not read: {error}"),
                },
            );
        }
        pause(1_500).await;
    }
}

/// Kill machines `crashes` times, sometimes with their power, and start them again.
async fn operate(world: Arc<World>, crashes: u64) {
    for _ in 0..crashes {
        pause(20_000).await;
        let machine = &world.machines[pick(world.machines.len())];
        let bmux = lock(&machine.running).take();
        let Some(bmux) = bmux else { continue };
        let power = one_in(2);
        log(machine.node, if power { "power cut" } else { "killed" });
        if let Err(error) = bmux.crash(power) {
            world.fail(
                Invariant::KeepsIdentity,
                format!("{}: {error}", machine.node),
            );
        }
        pause(5_000).await;
        world.start(machine).await;
    }
}

/// The relays, while they serve.
type Relays = Vec<Option<SimRelay>>;

fn start_relay(node: &str) -> Option<SimRelay> {
    SimRelay::spawn(node, None).ok()
}

/// Break links and relays while the machines work, then mend everything.
async fn weather(world: Arc<World>) -> Relays {
    let mut relays: Relays = RELAYS.iter().map(|node| start_relay(node)).collect();
    let nodes: Vec<&str> = world.machines.iter().map(|machine| machine.node).collect();
    while world.faulty.load(Ordering::SeqCst) {
        let (one, relay, kind) = (nodes[pick(nodes.len())], pick(RELAYS.len()), draw(8));
        let rest: Vec<&str> = nodes.iter().copied().filter(|node| *node != one).collect();
        let other = rest[pick(rest.len())];
        log(
            "weather",
            format!("{kind} for {one}, {other} or {}", RELAYS[relay]),
        );
        match kind {
            0 => switchy_network::partition([one], rest.iter().copied().chain(RELAYS)),
            1 => switchy_network::partition([one], [other]),
            2 => switchy_network::partition_one_way([one], [other]),
            3 => switchy_network::partition([one], [RELAYS[relay]]),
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
        pause(8_000).await;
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

/// Set up the run's network, and the environment its programs start with.
fn start_run() {
    switchy_time::simulator::set_step_multiplier(1);
    sim_support::watch_run();
    switchy_network::set_default_policy(LinkPolicy {
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(2 + draw(40)),
        loss: [0.0, 0.01, 0.03][pick(3)],
        duplicate: if one_in(3) { 0.02 } else { 0.0 },
        reorder: one_in(2),
    });
    switchy_env::simulator::isolate(
        [
            ("BMUX_CONFIG_DIR", "/etc/bmux"),
            ("BMUX_DATA_DIR", "/state/data"),
            ("BMUX_LOG_DIR", "/state/logs"),
            ("BMUX_RUNTIME_DIR", "/run/bmux"),
            ("BMUX_STATE_DIR", "/state/bmux"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
}

/// Invariant 5, with every machine and link working.
async fn settle(world: &World) {
    let deadline = switchy_time::Instant::now() + JOINING * 2;
    for machine in &world.machines {
        while machine.leaving.load(Ordering::SeqCst) {
            checked(Invariant::Recovers);
            if deadline.remaining().is_zero() {
                world.fail(
                    Invariant::Recovers,
                    format!("{} could not finish leaving", machine.node),
                );
                return;
            }
            world.leave(machine).await;
        }
        while !is_member(machine) {
            checked(Invariant::Recovers);
            if deadline.remaining().is_zero() {
                world.fail(
                    Invariant::Recovers,
                    format!("{} could not join", machine.node),
                );
                return;
            }
            world.join(machine, &world.machines[0]).await;
            pause(1_000).await;
        }
    }
    // Every member serves, has every machine active, and at once the same revision.
    let mut last = String::new();
    loop {
        checked(Invariant::Recovers);
        let mut views = Vec::new();
        for machine in &world.machines {
            match world.read(machine).await {
                Ok(view) => views.push(view),
                Err(error) => last = format!("{} does not serve: {error}", machine.node),
            }
        }
        if views.len() == world.machines.len() {
            let active = |view: &ControlStateView| {
                view.members
                    .iter()
                    .filter(|member| member.state == ClusterMemberState::Active)
                    .count()
            };
            if views
                .iter()
                .all(|view| view.revision == views[0].revision && active(view) == views.len())
            {
                return;
            }
            last = format!(
                "members do not agree: {:?}",
                views.iter().map(describe).collect::<Vec<_>>()
            );
        }
        if deadline.remaining().is_zero() {
            world.fail(Invariant::Recovers, last);
            return;
        }
        switchy_async::time::sleep(Duration::from_secs(1)).await;
    }
}

/// A number below `bound` for the revocation, drawn apart from the rest of the workload: seeds
/// recorded before there was one keep their runs until then.
fn draw_revocation(bound: usize) -> usize {
    let drawn = switchy_simulation::stream("cluster_revocation")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(bound.max(1) as u64);
    usize::try_from(drawn).unwrap_or_default()
}

/// Have one member revoke another, which may lead, while a machine may be killed: invariant 7.
/// Its owner asks again while that fails.
async fn revoke(world: &World) {
    let machines = &world.machines;
    let revoker = draw_revocation(machines.len());
    let target = (revoker + 1 + draw_revocation(machines.len() - 1)) % machines.len();
    let (by, out) = (&machines[revoker], &machines[target]);
    let Some(node_id) = lock(&out.identity).as_ref().map(|now| now.node_id.clone()) else {
        return;
    };
    let killing = async {
        if draw_revocation(2) == 0 {
            return;
        }
        let machine = &machines[draw_revocation(machines.len())];
        let after = draw_revocation(1_500);
        switchy_async::time::sleep(Duration::from_millis(after as u64)).await;
        let bmux = lock(&machine.running).take();
        let Some(bmux) = bmux else { return };
        log(machine.node, "killed");
        if let Err(error) = bmux.crash(draw_revocation(2) == 0) {
            let what = format!("{}: {error}", machine.node);
            world.fail(Invariant::KeepsIdentity, what);
        }
        world.start(machine).await;
    };
    let revoking = async {
        let deadline = switchy_time::Instant::now() + JOINING;
        loop {
            checked(Invariant::RevokedIsOut);
            let answer = match running(by) {
                Some(bmux) => {
                    log(by.node, format!("revokes {}", out.node));
                    let named = vec![node_id.clone()];
                    bmux.command(ANSWER, "cluster-member-revoke", named).await
                }
                None => Err(AskError::Failed("it is down".to_owned())),
            };
            log(by.node, format!("revoked {}: {answer:?}", out.node));
            let Err(error) = answer else { return true };
            if deadline.remaining().is_zero() {
                world.fail(
                    Invariant::RevokedIsOut,
                    format!("{} could not revoke {}: {error}", by.node, out.node),
                );
                return false;
            }
            switchy_async::time::sleep(Duration::from_secs(2)).await;
        }
    };
    let (done, ()) = switchy_async::join!(revoking, killing);
    if !done {
        return;
    }
    if let Some(bmux) = running(out) {
        world
            .not_served(out, &bmux, Invariant::RevokedIsOut, "was revoked")
            .await;
    }
    for machine in machines.iter().filter(|machine| machine.node != out.node) {
        world.create(machine).await;
        let deadline = switchy_time::Instant::now() + JOINING;
        loop {
            checked(Invariant::RevokedIsOut);
            let view = world.read(machine).await;
            if let Ok(view) = &view {
                let state = view
                    .members
                    .iter()
                    .find(|member| member.node_id == node_id)
                    .map(|member| member.state);
                if state != Some(ClusterMemberState::Revoked) {
                    let what = format!("{} has {} as {state:?}", machine.node, out.node);
                    world.fail(Invariant::RevokedIsOut, what);
                }
                break;
            }
            if deadline.remaining().is_zero() {
                world.fail(
                    Invariant::RevokedIsOut,
                    format!(
                        "{} does not serve without {}: {view:?}",
                        machine.node, out.node
                    ),
                );
                break;
            }
            switchy_async::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// Invariant 9: let every thread end with the run.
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

/// Found the cluster on the first machine.
async fn found(world: &World) {
    let founder = &world.machines[0];
    let Some(bmux) = running(founder) else { return };
    let named = [CLUSTER_NAME, "--node-name", founder.node].map(str::to_owned);
    let created = bmux.command(SETTLE, "cluster-create", named.to_vec()).await;
    log(founder.node, format!("creates the cluster: {created:?}"));
    if created.is_err() || !world.note_identity(founder, &bmux).await {
        world.fail(
            Invariant::Recovers,
            format!("the cluster was not created: {created:?}"),
        );
    }
    founder.joined.store(true, Ordering::SeqCst);
}

/// One run's workload.
///
/// # Errors
///
/// * Every invariant violated, one line each
pub async fn run_workload() -> Result<(), Vec<String>> {
    start_run();
    let count = 2 + pick(3);
    let (crashes, stormy) = (draw(5), !one_in(4));
    sim_support::shape(vec![
        format!("machines:{count}"),
        format!("crashes:{crashes}"),
        format!("stormy:{stormy}"),
    ]);
    let mut machines = Vec::new();
    for node in &NODES[..count] {
        machines.push(Machine {
            node,
            disk: machine::new_disk().map_err(|error| vec![format!("{node}: {error}")])?,
            running: Mutex::new(None),
            identity: Mutex::new(None),
            joined: AtomicBool::new(false),
            leaving: AtomicBool::new(false),
        });
    }
    let world = Arc::new(World {
        machines,
        acknowledged: Mutex::new(BTreeMap::new()),
        newest: AtomicU64::new(0),
        states: Mutex::new(BTreeMap::new()),
        joining: switchy_async::sync::Mutex::new(()),
        faulty: AtomicBool::new(stormy),
        violations: Mutex::new(Vec::new()),
    });
    let weather = switchy_async::task::spawn(weather(Arc::clone(&world)));
    for machine in &world.machines {
        world.start(machine).await;
    }
    found(&world).await;
    let mut working = vec![(
        "operator",
        switchy_async::task::spawn(operate(Arc::clone(&world), crashes)),
    )];
    for (index, machine) in world.machines.iter().enumerate() {
        let actions = 3 + draw(10);
        working.push((
            machine.node,
            switchy_async::task::spawn(own(Arc::clone(&world), index, actions)),
        ));
    }
    for (who, work) in working {
        if let Err(error) = work.await {
            world.fail(Invariant::Recovers, format!("{who} died: {error}"));
        }
    }
    world.faulty.store(false, Ordering::SeqCst);
    let relays = weather.await.unwrap_or_default();
    log("weather", "clears");
    settle(&world).await;
    if lock(&world.violations).is_empty() && draw_revocation(3) > 0 {
        revoke(&world).await;
    }
    for machine in &world.machines {
        checked(Invariant::Stops);
        let bmux = lock(&machine.running).take();
        if let Some(bmux) = bmux
            && let Err(error) = bmux.stop().await
        {
            world.fail(Invariant::Stops, format!("{}: {error}", machine.node));
        }
    }
    drop(relays);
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
