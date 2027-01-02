//! Runs the pure consensus engine against durable storage, peers and timers.
//!
//! One task owns the [`Engine`] and applies its effects. Durable effects run in
//! issue order on a single storage worker (blocking work off the async thread),
//! and only their completion is fed back to the engine. Outbound peer requests
//! are request/response calls whose replies re-enter as authenticated messages;
//! an inbound request waits for the engine's matching reply. Everything goes
//! through `switchy_async`, so the same code runs under deterministic simulation.

use crate::consensus_campaign::{RoundTrips, Wait};
use crate::consensus_engine::{
    Effect, Engine, Input, Message, NodeId, Rejection, StopReason, TimerKind, Write,
};
use crate::consensus_model::{LogIdentity, LogIndex, Membership, StoredMembership, Term};
use crate::consensus_split::SplitVote;
use bmux_plugin_sdk::rt::time::Instant;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::Duration;
use switchy_async::sync::watch;
use switchy_async::sync::{mpsc, oneshot};
use switchy_thread::sync::Arc;

#[cfg(test)]
mod tests;

const INBOX_CAPACITY: usize = 256;

/// A published snapshot and the boundary and membership its bytes carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotObject {
    pub bytes: Vec<u8>,
    pub last_included: LogIdentity,
    pub membership: StoredMembership,
}

/// Durable authority, driven in issue order by one worker. Implementations block.
/// It moves in and out of blocking work, which the simulator requires to be `Unpin`.
pub trait Storage: Send + Unpin + 'static {
    /// The applied state a linearizable read observes.
    type View: Send + Unpin + 'static;

    /// # Errors
    /// Any failure stops the engine; durability is then uncertain.
    fn write(&mut self, write: &Write) -> io::Result<()>;

    /// Install the snapshot staged from `from` through `last_included`.
    /// # Errors
    /// Any failure stops the engine.
    fn install_snapshot(
        &mut self,
        from: NodeId,
        last_included: LogIdentity,
        membership: &StoredMembership,
    ) -> io::Result<()>;

    /// Apply committed entries through `through` in one durable transaction and
    /// return each application entry's response by log identity.
    /// # Errors
    /// Any failure stops the engine.
    fn apply(&mut self, through: LogIdentity) -> io::Result<Vec<(LogIdentity, Vec<u8>)>>;

    /// Snapshot and compact through the applied position when worthwhile.
    /// # Errors
    /// Any failure stops the engine.
    fn compact(&mut self) -> io::Result<Option<(LogIdentity, StoredMembership)>>;

    /// The latest published snapshot, which covers every compacted entry,
    /// publishing one first when none is current. `None` when there is nothing
    /// to send yet.
    /// # Errors
    /// Any failure stops the engine.
    fn snapshot(&mut self) -> io::Result<Option<SnapshotObject>>;

    /// # Errors
    /// Read failure is reported to the reader, not treated as empty state.
    fn read(&mut self) -> io::Result<Self::View>;

    /// Whether an operation failed because the disk was full, and nothing else is wrong.
    fn out_of_space(&self) -> bool {
        false
    }

    /// Release durable ownership.
    /// # Errors
    /// Reports incomplete cleanup.
    fn close(self) -> io::Result<()>;
}

/// Called whenever the peer answered a part of a snapshot transfer.
pub type Moved = Arc<dyn Fn() + Send + Sync>;

pub type Reply = Pin<Box<dyn Future<Output = Option<Message>> + Send>>;

/// Authenticated request/response transport to peers.
pub trait Transport: Send + Sync + 'static {
    /// Send a request and return the peer's reply, or `None` when unavailable.
    fn call(&self, to: NodeId, message: Message) -> Reply;
    /// Stage `snapshot` on `to` and install it there, returning the peer's
    /// `SnapshotReply`, or `None` when the attempt failed and should be retried.
    /// A transfer may take long; `moved` tells the leader that the peer still answers.
    fn send_snapshot(
        &self,
        to: NodeId,
        term: Term,
        seq: u64,
        snapshot: SnapshotObject,
        moved: Moved,
    ) -> Reply;
}

/// Draws an election deadline within `[min, max]`.
pub type Jitter = Box<dyn FnMut(Duration, Duration) -> Duration + Send>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    Rejected(Rejection),
    /// The proposal's slot was taken by another entry; it did not apply.
    Superseded,
    /// The engine stopped; the outcome may be unknown.
    Stopped(Option<StopReason>),
    Storage(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub term: Term,
    pub leader: Option<NodeId>,
    pub commit: Option<LogIdentity>,
    pub applied: Option<LogIdentity>,
    /// Voters in the committed uniform configuration; zero while joint or absent.
    pub committed_voters: usize,
    /// Node records (voters and learners) in the committed uniform configuration.
    pub committed_members: usize,
    /// Voters of the committed uniform configuration; empty while joint or absent.
    pub committed_voter_ids: Vec<NodeId>,
    pub last_log: Option<LogIdentity>,
    pub voted_for: Option<NodeId>,
    /// Why the node stopped, if its storage failed.
    pub failure: Option<StorageFailure>,
}

/// A storage failure, which ends the node that had it: it can no longer say what is durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageFailure {
    pub error: String,
    /// The disk was full: a new node over the same store can take over once it is not.
    pub out_of_space: bool,
}

fn status(engine: &Engine, failure: Option<StorageFailure>) -> Status {
    Status {
        term: engine.term(),
        leader: engine.leader_hint(),
        commit: engine.commit(),
        applied: engine.applied(),
        committed_voters: engine.committed_membership().map_or(0, |stored| {
            match stored.membership.configurations() {
                [voters] => voters.len(),
                _ => 0,
            }
        }),
        committed_members: engine.committed_membership().map_or(0, |stored| {
            if stored.membership.configurations().len() == 1 {
                stored.membership.nodes().len()
            } else {
                0
            }
        }),
        committed_voter_ids: engine
            .committed_membership()
            .map_or_else(Vec::new, |stored| {
                match stored.membership.configurations() {
                    [voters] => voters.iter().copied().collect(),
                    _ => Vec::new(),
                }
            }),
        last_log: engine.last_log(),
        voted_for: engine.hard_state().voted_for,
        failure,
    }
}

enum Command<V> {
    Inbound {
        from: NodeId,
        message: Message,
        reply: Option<oneshot::Sender<Message>>,
        /// How long the peer took, if this answers a call.
        took: Option<Duration>,
    },
    Propose {
        payload: Vec<u8>,
        respond: oneshot::Sender<Result<Vec<u8>, ClientError>>,
    },
    ChangeMembership {
        target: Membership,
        respond: oneshot::Sender<Result<LogIdentity, ClientError>>,
    },
    Read {
        respond: oneshot::Sender<Result<V, ClientError>>,
    },
    ReadLocal {
        respond: oneshot::Sender<Result<V, ClientError>>,
    },
    /// A snapshot transfer ended without a usable reply; retry on a heartbeat.
    SnapshotFailed {
        peer: NodeId,
        seq: u64,
    },
    /// The peer answered a part of a snapshot transfer.
    SnapshotMoved {
        peer: NodeId,
        seq: u64,
    },
    Shutdown,
}

enum Operation {
    Write(u64, Write),
    Install(u64, NodeId, LogIdentity, StoredMembership),
    Apply(LogIdentity),
    Compact,
    Snapshot(NodeId, Term, u64),
    Read(u64),
}

enum Completion<V> {
    Durable(u64),
    Applied(LogIdentity, Vec<(LogIdentity, Vec<u8>)>),
    Compacted(Option<(LogIdentity, StoredMembership)>),
    Snapshot(NodeId, Term, u64, Option<SnapshotObject>),
    Read(u64, io::Result<V>),
    Failed(StorageFailure),
}

/// A running consensus node.
pub struct Driver<V> {
    commands: mpsc::BoundedSender<Command<V>>,
    status: watch::Receiver<Status>,
    task: Option<bmux_plugin_sdk::rt::JoinHandle<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverConfig {
    /// Compact after this many entries are applied past the last snapshot.
    pub compaction_interval: u64,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            compaction_interval: 128,
        }
    }
}

impl<V: Send + Unpin + 'static> Driver<V> {
    /// Start a node from its recovered engine and the effects recovery produced.
    pub fn start<S, T>(
        engine: Engine,
        initial: Vec<Effect>,
        storage: S,
        transport: Arc<T>,
        jitter: Jitter,
        config: DriverConfig,
    ) -> Self
    where
        S: Storage<View = V>,
        T: Transport,
    {
        let (commands, inbox) = mpsc::channel(INBOX_CAPACITY);
        let (status_tx, status_rx) = watch::channel(status(&engine, None));
        let loopback = commands.downgrade();
        let task = bmux_plugin_sdk::rt::spawn(async move {
            run(Run {
                engine,
                initial,
                storage,
                transport,
                jitter,
                config,
                inbox,
                loopback,
                status: status_tx,
            })
            .await;
        });
        Self {
            commands,
            status: status_rx,
            task: Some(task),
        }
    }

    #[must_use]
    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    #[must_use]
    pub fn watch(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    /// Deliver an authenticated inbound request and wait for the engine's reply.
    pub async fn request(&self, from: NodeId, message: Message) -> Option<Message> {
        let (reply, receive) = oneshot::channel();
        self.commands
            .send(Command::Inbound {
                from,
                message,
                reply: Some(reply),
                took: None,
            })
            .await
            .ok()?;
        receive.await.ok()
    }

    /// Propose application bytes and wait for their durable application.
    /// # Errors
    /// Rejection, supersession, or stop. Dropping the future stops waiting only.
    pub async fn propose(&self, payload: Vec<u8>) -> Result<Vec<u8>, ClientError> {
        let (respond, receive) = oneshot::channel();
        self.commands
            .send(Command::Propose { payload, respond })
            .await
            .map_err(|_| ClientError::Stopped(None))?;
        receive.await.map_err(|_| ClientError::Stopped(None))?
    }

    /// # Errors
    /// Rejection or stop.
    pub async fn change_membership(&self, target: Membership) -> Result<LogIdentity, ClientError> {
        let (respond, receive) = oneshot::channel();
        self.commands
            .send(Command::ChangeMembership { target, respond })
            .await
            .map_err(|_| ClientError::Stopped(None))?;
        receive.await.map_err(|_| ClientError::Stopped(None))?
    }

    /// A quorum-confirmed read of applied state.
    /// # Errors
    /// Rejection (not leader / not ready), stop, or storage read failure.
    pub async fn read(&self) -> Result<V, ClientError> {
        let (respond, receive) = oneshot::channel();
        self.commands
            .send(Command::Read { respond })
            .await
            .map_err(|_| ClientError::Stopped(None))?;
        receive.await.map_err(|_| ClientError::Stopped(None))?
    }

    /// This node's applied state without quorum confirmation; it may be stale.
    /// # Errors
    /// Stop or storage read failure.
    pub async fn read_local(&self) -> Result<V, ClientError> {
        let (respond, receive) = oneshot::channel();
        self.commands
            .send(Command::ReadLocal { respond })
            .await
            .map_err(|_| ClientError::Stopped(None))?;
        receive.await.map_err(|_| ClientError::Stopped(None))?
    }

    /// Ends the engine as a failed disk does, while callers hold this driver.
    #[cfg(test)]
    pub async fn end(&self) {
        let _ = self.commands.send(Command::Shutdown).await;
        self.commands.closed().await;
    }

    /// Stop admission, finish storage work, and release durable ownership.
    pub async fn shutdown(mut self) {
        let _ = self.commands.send(Command::Shutdown).await;
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

struct Run<S: Storage, T> {
    engine: Engine,
    initial: Vec<Effect>,
    storage: S,
    transport: Arc<T>,
    jitter: Jitter,
    config: DriverConfig,
    inbox: mpsc::BoundedReceiver<Command<S::View>>,
    loopback: mpsc::WeakBoundedSender<Command<S::View>>,
    status: watch::Sender<Status>,
}

/// Engine-loop state other than the engine itself.
struct Loop<V> {
    election: Option<(u64, Instant)>,
    /// When the election deadline passes unless this node campaigns sooner.
    election_deadline: Instant,
    round_trips: RoundTrips,
    /// When this node campaigns, as it just refused a candidate that cannot win its vote, or heard
    /// that the vote was split.
    campaign_in: Option<Wait>,
    /// When this node stood last, and what it learned about that term since.
    stood: Instant,
    split: SplitVote,
    /// How long the election deadline that is set was drawn to be.
    election_wait: Duration,
    heartbeat: Option<(u64, Instant)>,
    replies: BTreeMap<(NodeId, u8, u64), oneshot::Sender<Message>>,
    next_token: u64,
    proposals: BTreeMap<u64, oneshot::Sender<Result<Vec<u8>, ClientError>>>,
    proposed: BTreeMap<LogIndex, (LogIdentity, u64)>,
    changes: BTreeMap<u64, oneshot::Sender<Result<LogIdentity, ClientError>>>,
    reads: BTreeMap<u64, oneshot::Sender<Result<V, ClientError>>>,
    applied_since_compaction: u64,
    compacting: bool,
    failure: Option<StorageFailure>,
}

const fn reply_key(message: &Message) -> Option<(u8, u64)> {
    match message {
        Message::VoteReply { .. } => Some((0, 0)),
        Message::AppendReply { seq, .. } => Some((1, *seq)),
        Message::SnapshotReply { seq, .. } => Some((2, *seq)),
        _ => None,
    }
}

const fn request_key(message: &Message) -> Option<(u8, u64)> {
    match message {
        Message::Vote { .. } => Some((0, 0)),
        Message::Append { seq, .. } => Some((1, *seq)),
        Message::Snapshot { seq, .. } => Some((2, *seq)),
        _ => None,
    }
}

// One state machine owns admission, effects, storage completion and shutdown so
// cancellation cannot transfer durable ownership.
#[allow(clippy::too_many_lines)]
async fn run<S: Storage, T: Transport>(run: Run<S, T>) {
    let Run {
        mut engine,
        initial,
        storage,
        transport,
        mut jitter,
        config,
        mut inbox,
        loopback,
        status,
    } = run;
    let (operations, storage_inbox) = mpsc::unbounded_channel::<Operation>();
    let (completions_tx, mut completions) = mpsc::unbounded_channel::<Completion<S::View>>();
    let worker = bmux_plugin_sdk::rt::spawn(storage_worker(storage, storage_inbox, completions_tx));
    let mut state = Loop {
        election: None,
        election_deadline: Instant::now(),
        round_trips: RoundTrips::default(),
        campaign_in: None,
        stood: Instant::now(),
        split: SplitVote::default(),
        election_wait: Duration::ZERO,
        heartbeat: None,
        replies: BTreeMap::new(),
        next_token: 0,
        proposals: BTreeMap::new(),
        proposed: BTreeMap::new(),
        changes: BTreeMap::new(),
        reads: BTreeMap::new(),
        applied_since_compaction: 0,
        compacting: false,
        failure: None,
    };
    let mut effects = initial;
    loop {
        let stopped = apply_effects(
            &engine,
            std::mem::take(&mut effects),
            &mut state,
            &operations,
            &transport,
            &loopback,
            &mut jitter,
        );
        // Only now: a node that led or campaigned before has got a new deadline.
        if let Some((min, max)) = state.campaign_in.take()
            && let Some((_, at)) = &mut state.election
        {
            let now = Instant::now();
            *at = (now + jitter(min, max)).min(state.election_deadline);
            state.election_wait = at.saturating_duration_since(now);
            switchy_log::debug!(
                node_id = %engine.id(),
                term = engine.term().0,
                wait_ms = state.election_wait.as_millis(),
                "consensus election deadline brought forward"
            );
        }
        let _ = status.send(self::status(&engine, state.failure.clone()));
        if stopped {
            fail_all(&mut state, engine.stopped());
            break;
        }
        let deadline = [state.election, state.heartbeat]
            .into_iter()
            .flatten()
            .map(|(_, at)| at)
            .min();
        let sleep = async move {
            match deadline {
                Some(at) => bmux_plugin_sdk::rt::time::sleep_until(at).await,
                None => std::future::pending::<()>().await,
            }
        };
        switchy_async::select! {
            biased;
            completion = completions.recv() => {
                let Some(completion) = completion else {
                    effects = engine.handle(Input::PersistFailed { id: u64::MAX });
                    continue;
                };
                effects = if let Completion::Snapshot(to, term, seq, snapshot) = completion {
                    // Publication is ordered on the storage worker; the transfer is not.
                    send_snapshot(&mut engine, &transport, &loopback, to, term, seq, snapshot)
                } else {
                    on_completion(&mut engine, &mut state, completion, &operations, config)
                };
            }
            command = inbox.recv() => {
                match command {
                    None | Some(Command::Shutdown) => break,
                    Some(command) => {
                        effects = on_command(&mut engine, &mut state, command, &operations);
                    }
                }
            }
            () = sleep => {
                let now = Instant::now();
                let mut fired = Vec::new();
                for (kind, timer) in [
                    (TimerKind::Election, &mut state.election),
                    (TimerKind::Heartbeat, &mut state.heartbeat),
                ] {
                    if let Some((generation, at)) = *timer
                        && at <= now
                    {
                        *timer = None;
                        if kind == TimerKind::Election && !engine.is_leader() {
                            switchy_log::debug!(
                                node_id = %engine.id(),
                                term = engine.term().0,
                                waited_ms = state.election_wait.as_millis(),
                                late_ms = (now - at).as_millis(),
                                last_log = %position(engine.last_log()),
                                "consensus election deadline passed"
                            );
                        }
                        fired.push(Input::Timer { kind, generation });
                    }
                }
                let term = engine.term();
                for input in fired {
                    effects.extend(engine.handle(input));
                }
                if engine.term() > term {
                    state.stood = now;
                    state.split.stands(engine.term());
                }
            }
        }
    }
    fail_all(&mut state, engine.stopped());
    drop(operations);
    let _ = worker.await;
    // Dropping the inbox does not wait for a command that is just being sent: nobody would read
    // it, and its caller would wait for ever, holding this driver and so the durable store.
    inbox.close();
    while inbox.recv().await.is_some() {}
}

fn fail_all<V>(state: &mut Loop<V>, reason: Option<StopReason>) {
    for (_, respond) in std::mem::take(&mut state.proposals) {
        let _ = respond.send(Err(ClientError::Stopped(reason)));
    }
    for (_, respond) in std::mem::take(&mut state.changes) {
        let _ = respond.send(Err(ClientError::Stopped(reason)));
    }
    for (_, respond) in std::mem::take(&mut state.reads) {
        let _ = respond.send(Err(ClientError::Stopped(reason)));
    }
    state.replies.clear();
    state.proposed.clear();
}

/// A log position as `term/index`.
fn position(identity: Option<LogIdentity>) -> String {
    identity.map_or_else(
        || "none".to_string(),
        |identity| format!("{}/{}", identity.term.0, identity.index.0),
    )
}

/// Why this node refuses `candidate` its vote in `term`, by what it knows when it is asked.
fn vote_refusal(
    engine: &Engine,
    candidate: NodeId,
    term: Term,
    last_log: Option<LogIdentity>,
) -> Option<&'static str> {
    let own = engine.hard_state();
    if term < own.term {
        return Some("its term is over");
    }
    if term == own.term && own.voted_for.is_some_and(|voted| voted != candidate) {
        return Some("this node voted for another one");
    }
    (LogIdentity::compare_freshness(last_log, engine.last_log()) == Ordering::Less)
        .then_some("its log is behind")
}

/// Records what an election is decided by: without it, one that takes long explains nothing.
fn log_vote_message(engine: &Engine, from: NodeId, message: &Message) {
    match message {
        Message::Vote { term, last_log } => switchy_log::debug!(
            node_id = %engine.id(), %from, term = term.0,
            last_log = %position(*last_log),
            own_term = engine.term().0,
            own_last_log = %position(engine.last_log()),
            leader = ?engine.leader_hint(),
            refusal = vote_refusal(engine, from, *term, *last_log).unwrap_or("none"),
            "consensus vote requested"
        ),
        Message::VoteReply { term, granted } => switchy_log::debug!(
            node_id = %engine.id(), %from, term = term.0, granted,
            own_term = engine.term().0,
            "consensus vote received"
        ),
        _ => {}
    }
}

fn on_command<V>(
    engine: &mut Engine,
    state: &mut Loop<V>,
    command: Command<V>,
    operations: &mpsc::UnboundedSender<Operation>,
) -> Vec<Effect> {
    state.next_token += 1;
    let token = state.next_token;
    match command {
        Command::Inbound {
            from,
            message,
            reply,
            took,
        } => {
            if let (Some(reply), Some((kind, seq))) = (reply, request_key(&message)) {
                state.replies.insert((from, kind, seq), reply);
            }
            if let Some(took) = took {
                state.round_trips.answered(from, took);
            }
            log_vote_message(engine, from, &message);
            let asked = matches!(message, Message::Vote { .. }).then(|| message.clone());
            let split = state
                .split
                .hears(engine, from, &message, state.stood.elapsed());
            let effects = engine.handle(Input::Message { from, message });
            state.campaign_in = split.or_else(|| {
                asked.and_then(|asked| state.round_trips.after_refusing(engine, from, &asked))
            });
            effects
        }
        Command::Propose { payload, respond } => {
            state.proposals.insert(token, respond);
            engine.handle(Input::Propose { token, payload })
        }
        Command::ChangeMembership { target, respond } => {
            state.changes.insert(token, respond);
            engine.handle(Input::ChangeMembership { token, target })
        }
        Command::Read { respond } => {
            state.reads.insert(token, respond);
            engine.handle(Input::Read { token })
        }
        Command::ReadLocal { respond } => {
            // Queued behind every apply already issued, like a confirmed read.
            state.reads.insert(token, respond);
            let _ = operations.send(Operation::Read(token));
            Vec::new()
        }
        Command::SnapshotFailed { peer, seq } => {
            engine.handle(Input::SnapshotSendFailed { peer, seq })
        }
        Command::SnapshotMoved { peer, seq } => engine.handle(Input::SnapshotMoved { peer, seq }),
        Command::Shutdown => Vec::new(),
    }
}

fn on_completion<V>(
    engine: &mut Engine,
    state: &mut Loop<V>,
    completion: Completion<V>,
    operations: &mpsc::UnboundedSender<Operation>,
    config: DriverConfig,
) -> Vec<Effect> {
    match completion {
        Completion::Durable(id) => engine.handle(Input::Persisted { id }),
        Completion::Failed(failure) => {
            state.failure = Some(failure);
            engine.handle(Input::PersistFailed { id: u64::MAX })
        }
        Completion::Applied(through, outcomes) => {
            let outcomes = outcomes
                .into_iter()
                .map(|(identity, response)| (identity.index, (identity, response)))
                .collect::<BTreeMap<_, _>>();
            let resolved = state
                .proposed
                .range(..=through.index)
                .map(|(index, _)| *index)
                .collect::<Vec<_>>();
            for index in resolved {
                let Some((identity, token)) = state.proposed.remove(&index) else {
                    continue;
                };
                if let Some(respond) = state.proposals.remove(&token) {
                    // Another entry at the proposal's index means it never applied.
                    let result = outcomes
                        .get(&index)
                        .filter(|(applied, _)| *applied == identity)
                        .map(|(_, response)| response.clone())
                        .ok_or(ClientError::Superseded);
                    let _ = respond.send(result);
                }
            }
            let previous = engine.applied().map_or(0, |applied| applied.index.0);
            state.applied_since_compaction += through.index.0.saturating_sub(previous);
            let effects = engine.handle(Input::Applied { through });
            if state.applied_since_compaction >= config.compaction_interval && !state.compacting {
                state.compacting = true;
                let _ = operations.send(Operation::Compact);
            }
            effects
        }
        Completion::Compacted(result) => {
            state.compacting = false;
            match result {
                Some((through, membership)) => {
                    state.applied_since_compaction = 0;
                    engine.handle(Input::Compacted {
                        through,
                        membership,
                    })
                }
                None => Vec::new(),
            }
        }
        Completion::Read(token, result) => {
            if let Some(respond) = state.reads.remove(&token) {
                let _ =
                    respond.send(result.map_err(|error| ClientError::Storage(error.to_string())));
            }
            Vec::new()
        }
        // Routed to `send_snapshot` by the loop, which owns the transport.
        Completion::Snapshot(..) => Vec::new(),
    }
}

/// Hand a published snapshot to the transport; its reply re-enters as a message.
fn send_snapshot<V: Send + 'static, T: Transport>(
    engine: &mut Engine,
    transport: &Arc<T>,
    loopback: &mpsc::WeakBoundedSender<Command<V>>,
    to: NodeId,
    term: Term,
    seq: u64,
    snapshot: Option<SnapshotObject>,
) -> Vec<Effect> {
    let Some(snapshot) = snapshot else {
        return engine.handle(Input::SnapshotSendFailed { peer: to, seq });
    };
    let notify = loopback.clone();
    let moved: Moved = Arc::new(move || {
        // With a full inbox the next part tells it.
        if let Some(sender) = notify.upgrade() {
            let _ = sender.try_send(Command::SnapshotMoved { peer: to, seq });
        }
    });
    let call = transport.send_snapshot(to, term, seq, snapshot, moved);
    let loopback = loopback.clone();
    bmux_plugin_sdk::rt::spawn(async move {
        let reply = call.await;
        if let Some(sender) = loopback.upgrade() {
            // A failed attempt must not re-enter as a reply: the engine would
            // resend at once. Clearing the attempt retries on the next heartbeat.
            let command = reply.map_or(Command::SnapshotFailed { peer: to, seq }, |message| {
                Command::Inbound {
                    from: to,
                    message,
                    reply: None,
                    took: None,
                }
            });
            let _ = sender.send(command).await;
        }
    });
    Vec::new()
}

/// Execute effects; returns whether the engine stopped.
fn apply_effects<V: Send + 'static, T: Transport>(
    engine: &Engine,
    mut effects: Vec<Effect>,
    state: &mut Loop<V>,
    operations: &mpsc::UnboundedSender<Operation>,
    transport: &Arc<T>,
    loopback: &mpsc::WeakBoundedSender<Command<V>>,
    jitter: &mut Jitter,
) -> bool {
    let mut stopped = false;
    while !effects.is_empty() {
        for effect in std::mem::take(&mut effects) {
            match effect {
                Effect::Persist { id, write } => {
                    let _ = operations.send(Operation::Write(id, write));
                }
                Effect::InstallSnapshot {
                    id,
                    from,
                    last_included,
                    membership,
                } => {
                    let _ =
                        operations.send(Operation::Install(id, from, last_included, membership));
                }
                Effect::Apply { through } => {
                    let _ = operations.send(Operation::Apply(through));
                }
                Effect::Send { to, message } => {
                    if let Some((kind, seq)) = reply_key(&message) {
                        if let Message::VoteReply { term, granted } = &message {
                            switchy_log::debug!(
                                node_id = %engine.id(), %to, term = term.0, granted,
                                "consensus vote answered"
                            );
                        }
                        if let Some(reply) = state.replies.remove(&(to, kind, seq)) {
                            let _ = reply.send(message);
                        }
                    } else {
                        let vote = match &message {
                            Message::Vote { term, .. } => Some(*term),
                            _ => None,
                        };
                        let call = transport.call(to, message);
                        forward_reply(to, vote, call, loopback.clone());
                    }
                }
                Effect::SendSnapshot { to, term, seq } => {
                    let _ = operations.send(Operation::Snapshot(to, term, seq));
                }
                Effect::SetTimer {
                    kind,
                    generation,
                    min,
                    max,
                } => {
                    let wait = jitter(min, max);
                    let at = Instant::now() + wait;
                    match kind {
                        TimerKind::Election => {
                            state.election = Some((generation, at));
                            state.election_deadline = at;
                            state.election_wait = wait;
                        }
                        TimerKind::Heartbeat => state.heartbeat = Some((generation, at)),
                    }
                }
                Effect::Proposed { token, identity } => {
                    state.proposed.insert(identity.index, (identity, token));
                }
                Effect::Rejected { token, reason } => {
                    if let Some(respond) = state.proposals.remove(&token) {
                        let _ = respond.send(Err(ClientError::Rejected(reason)));
                    } else if let Some(respond) = state.changes.remove(&token) {
                        let _ = respond.send(Err(ClientError::Rejected(reason)));
                    } else if let Some(respond) = state.reads.remove(&token) {
                        let _ = respond.send(Err(ClientError::Rejected(reason)));
                    }
                }
                Effect::MembershipProposed { token, identity } => {
                    if let Some(respond) = state.changes.remove(&token) {
                        let _ = respond.send(Ok(identity));
                    }
                }
                Effect::ReadReady { token, .. } => {
                    // Reads queue behind every apply already issued.
                    let _ = operations.send(Operation::Read(token));
                }
                Effect::ReadFailed { token } => {
                    if let Some(respond) = state.reads.remove(&token) {
                        let _ = respond.send(Err(ClientError::Rejected(Rejection::NotLeader {
                            hint: engine.leader_hint(),
                        })));
                    }
                }
                Effect::Stopped { .. } => stopped = true,
                // Elections are rare and explain every leadership-change
                // failure a client sees, so each one is recorded.
                Effect::Leadership { term, leader } => {
                    switchy_log::info!(
                        node_id = %engine.id(),
                        term = term.0,
                        leader = ?leader,
                        "consensus leadership changed"
                    );
                }
                Effect::ProtocolViolation { .. } => {}
            }
        }
    }
    stopped
}

/// The answer to a message for `to`, which asked for its vote in the term `vote` if any.
fn forward_reply<V: Send + 'static>(
    to: NodeId,
    vote: Option<Term>,
    call: Reply,
    loopback: mpsc::WeakBoundedSender<Command<V>>,
) {
    let asked = Instant::now();
    bmux_plugin_sdk::rt::spawn(async move {
        let Some(message) = call.await else {
            if let Some(term) = vote {
                switchy_log::debug!(%to, term = term.0, "consensus vote request got no answer");
            }
            return;
        };
        if let Some(sender) = loopback.upgrade() {
            let _ = sender
                .send(Command::Inbound {
                    from: to,
                    message,
                    reply: None,
                    took: Some(asked.elapsed()),
                })
                .await;
        }
    });
}

/// The single serialized owner of durable authority.
async fn storage_worker<S: Storage>(
    storage: S,
    mut operations: mpsc::UnboundedReceiver<Operation>,
    completions: mpsc::UnboundedSender<Completion<S::View>>,
) {
    let mut storage = Some(storage);
    let mut failed = false;
    while let Some(operation) = operations.recv().await {
        if failed {
            continue;
        }
        let Some(mut owned) = storage.take() else {
            break;
        };
        let joined = bmux_plugin_sdk::rt::spawn_blocking(move || {
            let completion = match operation {
                Operation::Write(id, write) => {
                    owned.write(&write).map(|()| Completion::Durable(id))
                }
                Operation::Install(id, from, last_included, membership) => owned
                    .install_snapshot(from, last_included, &membership)
                    .map(|()| {
                        switchy_log::info!(%from, index = last_included.index.0, "consensus snapshot installed");
                        Completion::Durable(id)
                    }),
                Operation::Apply(through) => owned
                    .apply(through)
                    .map(|outcomes| Completion::Applied(through, outcomes)),
                Operation::Compact => owned.compact().map(Completion::Compacted),
                Operation::Snapshot(to, term, seq) => owned
                    .snapshot()
                    .map(|snapshot| Completion::Snapshot(to, term, seq, snapshot)),
                Operation::Read(token) => Ok(Completion::Read(token, owned.read())),
            };
            (owned, completion)
        })
        .await;
        let completion = match joined {
            Ok((owned, completion)) => {
                let completion = completion.map_err(|error| StorageFailure {
                    error: error.to_string(),
                    out_of_space: owned.out_of_space(),
                });
                storage = Some(owned);
                completion
            }
            Err(error) => Err(StorageFailure {
                error: error.to_string(),
                out_of_space: false,
            }),
        };
        failed = completion.is_err();
        let _ = completions.send(completion.unwrap_or_else(Completion::Failed));
    }
    if let Some(storage) = storage {
        let _ = bmux_plugin_sdk::rt::spawn_blocking_for_operation(
            "bmux-cluster-storage-close",
            move || storage.close(),
        )
        .await;
    }
}
