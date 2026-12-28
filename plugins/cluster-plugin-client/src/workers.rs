//! The machines that run a workspace's panes, each followed on its own.
//!
//! One task per machine asks the ingress for the way there, connects, has the machine push its
//! panes' frames and passes them on. Tasks run side by side, and at most [`MAX_ASKED_AT_ONCE`]
//! ask at the same time, so a machine that is asleep holds up only its own panes. One that cannot
//! be followed is *down* here, which is what this session sees and never a claim about the pane's
//! process, and is asked again until it answers.
//!
//! A machine shows all panes it is asked for or none. When it refuses several, each is asked for
//! by itself, so that one it no longer runs does not hide the others. Those it shows are then
//! joined again: they are asked for together, and followed as they are until that is answered.

use crate::ingress::Ingress;
use crate::{ObserveTarget, observed_panes, route_plan};
use bmux_client::{AttachEndpointConnector, AttachStreamId, StreamingBmuxClient};
use bmux_cluster_plugin_api::cluster_types::{ExecutionRef, WorkerServiceError, WorkspaceId};
use bmux_cluster_plugin_api::{cluster_attach_state, cluster_worker_stream};
use bmux_pane_runtime_plugin_api::attach_runtime_state::{AttachPaneFrames, PaneFrame};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use switchy_async::sync::{Semaphore, mpsc};
use switchy_async::time::Instant;

/// How many machines are asked for their panes at the same time.
const MAX_ASKED_AT_ONCE: usize = 16;

/// How long a machine may be silent before it is down (ADR-0004: unavailable after 5 seconds
/// without contact).
pub const SILENCE_LIMIT: Duration = Duration::from_secs(5);

/// How often a machine that sends nothing is asked for a sign of life (ADR-0004).
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

/// How many heartbeats in a row may pass without a sign of life. Counted rather than timed, so
/// that a viewer that was itself stopped for a while does not take its machines for silent.
const MISSED_HEARTBEATS: u64 = SILENCE_LIMIT.as_secs() / HEARTBEAT_INTERVAL.as_secs();

/// How long one attempt to follow a machine may take. A slow one that is shown as down already
/// may still succeed.
const ATTEMPT_LIMIT: Duration = Duration::from_secs(15);

/// Waits before a machine is asked again, by how many attempts failed in a row; the last one
/// goes on for as long as it stays down.
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// How long after panes of one machine were asked for together, to join their connections, that is
/// done again: it may refuse them together for longer.
const JOIN_INTERVAL: Duration = Duration::from_secs(60);

/// Why a machine's panes cannot be followed now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Down {
    /// It gave no answer, or none can be asked for. Its panes may well be running.
    Unreachable { reason: String },
    /// It answered that it cannot show them.
    Refused { reason: String },
}

/// What the tasks report to the session.
pub enum WorkerEvent {
    /// The task's machine is being asked: it was the task's turn.
    Asking { task: u64 },
    /// The task's machine pushes the panes named here from now on.
    Following {
        task: u64,
        panes: BTreeMap<switchy_uuid::Uuid, AttachStreamId>,
    },
    /// Frames a machine pushed, as one batch.
    Frames { task: u64, frames: Vec<PaneFrame> },
    /// The task ended.
    Ended { task: u64, end: End },
}

/// How a task ended.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// The machine could not be followed.
    Failed {
        down: Down,
        /// The machine or the ingress knows another execution of a pane.
        moved: bool,
    },
    /// The connection it was followed over ended.
    Closed { reason: String },
    /// The machine stopped answering.
    Silent,
}

/// One pane to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Followed {
    pub stream_id: AttachStreamId,
    pub execution: ExecutionRef,
}

/// A task that is ended when it is dropped, which closes its connection.
pub struct OwnedTask(switchy_async::task::JoinHandle<()>);

impl OwnedTask {
    pub fn spawn(future: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(switchy_async::task::spawn(future))
    }
}

impl Drop for OwnedTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A connection a machine pushes frames over: the panes it names, and since when.
struct Link {
    panes: BTreeMap<switchy_uuid::Uuid, AttachStreamId>,
    since: Instant,
}

/// Panes of one machine, followed together.
struct Group {
    node: String,
    followed: Vec<Followed>,
    /// The task that asks for them or passes their frames on, by its number.
    task: Option<(u64, OwnedTask)>,
    link: Option<Link>,
    /// Since when the machine has been asked, or lost, without an answer; it is down once that
    /// takes too long. Waiting for its turn to be asked is no silence of the machine.
    silent_since: Option<Instant>,
    down: Option<Down>,
    failures: usize,
    retry_at: Option<Instant>,
    /// It is to take the place of the machine's other linked groups, which go on until it is
    /// linked, or for good when it fails.
    joins: bool,
}

/// The machines of the panes in view.
pub struct Workers {
    connector: Arc<dyn AttachEndpointConnector>,
    ingress: Ingress,
    workspace: WorkspaceId,
    principal_id: String,
    asking: Arc<Semaphore>,
    groups: Vec<Group>,
    /// When the panes of a machine were last asked for together to join its groups, by node id.
    joined_at: BTreeMap<String, Instant>,
    next_task: u64,
    events_tx: mpsc::UnboundedSender<WorkerEvent>,
    events: mpsc::UnboundedReceiver<WorkerEvent>,
}

/// What an event changed for the session.
#[derive(Debug, Default)]
pub struct Applied {
    /// Frames to apply, in order.
    pub frames: Vec<(AttachStreamId, PaneFrame)>,
    /// Streams now followed over a new connection.
    pub following: Vec<AttachStreamId>,
    /// Streams whose machine is down since this event.
    pub down: Vec<AttachStreamId>,
    /// The layout may have changed.
    pub moved: bool,
}

impl Workers {
    pub fn new(
        connector: Arc<dyn AttachEndpointConnector>,
        ingress: Ingress,
        workspace: WorkspaceId,
        principal_id: String,
    ) -> Self {
        let (events_tx, events) = mpsc::unbounded_channel();
        Self {
            connector,
            ingress,
            workspace,
            principal_id,
            asking: Arc::new(Semaphore::new(MAX_ASKED_AT_ONCE)),
            groups: Vec::new(),
            joined_at: BTreeMap::new(),
            next_task: 0,
            events_tx,
            events,
        }
    }

    /// Follow exactly `wanted`, by node id. Panes followed already go on as they are; new ones
    /// are asked for at once.
    pub fn follow(&mut self, mut wanted: BTreeMap<String, Vec<Followed>>) {
        self.groups.retain(|group| !group.joins);
        for group in &mut self.groups {
            let wanted = wanted.get_mut(&group.node);
            group.followed.retain(|followed| {
                wanted
                    .as_ref()
                    .is_some_and(|wanted| wanted.contains(followed))
            });
            if let Some(wanted) = wanted {
                wanted.retain(|pane| !group.followed.contains(pane));
            }
        }
        self.groups.retain(|group| !group.followed.is_empty());
        for (node, followed) in wanted {
            if !followed.is_empty() {
                self.ask_for(node, followed, false);
            }
        }
    }

    /// What is followed or asked for, by node id.
    pub fn followed(&self) -> BTreeMap<String, Vec<Followed>> {
        let mut followed = BTreeMap::<String, Vec<Followed>>::new();
        for group in self.groups.iter().filter(|group| !group.joins) {
            followed
                .entry(group.node.clone())
                .or_default()
                .extend(group.followed.iter().cloned());
        }
        followed
    }

    /// Stop following every machine.
    pub fn clear(&mut self) {
        self.groups.clear();
    }

    /// Why the machine of `stream_id` is down, if it is.
    pub fn down(&self, stream_id: &AttachStreamId) -> Option<&Down> {
        self.group_of(stream_id)?.down.as_ref()
    }

    /// Whether frames of `stream_id` can arrive now.
    pub fn linked(&self, stream_id: &AttachStreamId) -> bool {
        self.group_of(stream_id)
            .is_some_and(|group| group.link.is_some())
    }

    fn group_of(&self, stream_id: &AttachStreamId) -> Option<&Group> {
        self.groups
            .iter()
            .find(|group| !group.joins && group.follows(stream_id))
    }

    /// The next event. Dropping the wait loses none.
    pub async fn event(&mut self) -> WorkerEvent {
        loop {
            // There is a sender here, so the channel never ends.
            if let Some(event) = self.events.recv().await {
                return event;
            }
        }
    }

    /// An event that is there already.
    pub fn ready_event(&mut self) -> Option<WorkerEvent> {
        self.events.try_recv().ok()
    }

    /// When [`Self::tick`] next has something to do.
    pub fn next_due(&self) -> Option<Instant> {
        self.groups
            .iter()
            .flat_map(|group| {
                let silent = group
                    .silent_since
                    .filter(|_| group.down.is_none() && !group.joins)
                    .map(|since| since + SILENCE_LIMIT);
                [silent, group.retry_at]
            })
            .flatten()
            .chain(self.next_join().map(|(at, _)| at))
            .min()
    }

    /// The next machine whose linked groups can be joined, and when. Not while one of its groups
    /// still waits for an answer: that one may be linked soon too.
    fn next_join(&self) -> Option<(Instant, &str)> {
        let mut linked = BTreeMap::<&str, (usize, Instant)>::new();
        for group in &self.groups {
            if let Some(link) = &group.link {
                let (count, since) = linked.entry(&group.node).or_insert((0, link.since));
                *count += 1;
                *since = link.since.max(*since);
            }
        }
        linked
            .into_iter()
            .filter(|(node, (count, _))| {
                *count > 1
                    && !self.groups.iter().any(|group| {
                        group.node == *node && group.link.is_none() && group.down.is_none()
                    })
            })
            .map(|(node, (_, since))| {
                let last = self.joined_at.get(node);
                (last.map_or(since, |last| *last + JOIN_INTERVAL), node)
            })
            .min()
    }

    /// Ask the machine `node` for the panes of its linked groups together.
    fn join(&mut self, node: String) {
        self.joined_at.insert(node.clone(), Instant::now());
        let followed = self
            .groups
            .iter()
            .filter(|group| group.node == node && group.link.is_some())
            .flat_map(|group| group.followed.iter().cloned())
            .collect();
        self.ask_for(node, followed, true);
    }

    /// Ask machines again whose wait is over, and give up on those silent for too long; returns
    /// the streams of the latter.
    pub fn tick(&mut self) -> Vec<AttachStreamId> {
        let now = Instant::now();
        let mut lost = Vec::new();
        for index in 0..self.groups.len() {
            let group = &mut self.groups[index];
            if !group.joins
                && group.down.is_none()
                && group
                    .silent_since
                    .is_some_and(|since| since + SILENCE_LIMIT <= now)
            {
                group.down = Some(silent());
                lost.extend(group.streams());
            }
            if group.retry_at.is_some_and(|at| at <= now) {
                self.ask(index);
            }
        }
        while let Some(node) = self
            .next_join()
            .filter(|(at, _)| *at <= now)
            .map(|(_, node)| node.to_string())
        {
            self.join(node);
        }
        lost
    }

    /// Take `event` into account. Events of tasks that were replaced are dropped.
    pub fn apply(&mut self, event: WorkerEvent) -> Applied {
        let mut applied = Applied::default();
        let task = match &event {
            WorkerEvent::Asking { task }
            | WorkerEvent::Following { task, .. }
            | WorkerEvent::Frames { task, .. }
            | WorkerEvent::Ended { task, .. } => *task,
        };
        let Some(index) = self.groups.iter().position(|group| {
            group
                .task
                .as_ref()
                .is_some_and(|(running, _)| *running == task)
        }) else {
            return applied;
        };
        let group = &mut self.groups[index];
        match event {
            WorkerEvent::Asking { .. } => {
                group.silent_since.get_or_insert_with(Instant::now);
            }
            WorkerEvent::Following { panes, .. } => {
                if group.joins {
                    // Its panes were followed all the time.
                    group.joins = false;
                } else {
                    applied.following.extend(panes.values().cloned());
                }
                group.link = Some(Link {
                    panes,
                    since: Instant::now(),
                });
                group.silent_since = None;
                group.down = None;
                group.failures = 0;
                self.leave_only(index);
            }
            WorkerEvent::Frames { frames, .. } => {
                if let Some(link) = &group.link {
                    applied.frames = frames
                        .into_iter()
                        .filter_map(|frame| Some((link.panes.get(&frame.pane_id)?.clone(), frame)))
                        .collect();
                }
            }
            WorkerEvent::Ended { end, .. } => {
                switchy_log::warn!(
                    node = group.node.as_str(),
                    ?end,
                    "cluster attach does not follow a worker"
                );
                self.end(index, end, &mut applied);
            }
        }
        applied
    }

    /// Give up the other groups that follow panes of the group at `index`.
    fn leave_only(&mut self, index: usize) {
        let kept = &self.groups[index];
        let Some((task, _)) = kept.task else {
            return;
        };
        let streams = kept.streams().collect::<Vec<_>>();
        self.groups.retain(|group| {
            group.task.as_ref().is_some_and(|(other, _)| *other == task)
                || !streams.iter().any(|stream_id| group.follows(stream_id))
        });
    }

    /// The frames of `stream_id` no longer follow its replica: a new connection is sent whole
    /// screens.
    pub fn restart(&mut self, stream_id: &AttachStreamId) {
        if let Some(group) = self
            .groups
            .iter_mut()
            .find(|group| !group.joins && group.follows(stream_id))
        {
            group.unlink();
        }
    }

    fn end(&mut self, index: usize, end: End, applied: &mut Applied) {
        if self.groups[index].joins {
            // The groups it was to join go on by themselves.
            self.groups.remove(index);
            return;
        }
        let group = &mut self.groups[index];
        match end {
            // It may only have been cut off, so the machine is asked again before its panes are
            // given up.
            End::Closed { .. } => group.unlink(),
            End::Silent => {
                group.unlink();
                group.down = Some(silent());
                applied.down.extend(group.streams());
            }
            End::Failed { down, moved } => {
                applied.moved = moved;
                group.task = None;
                if group.followed.len() > 1 && matches!(down, Down::Refused { .. }) {
                    let group = self.groups.remove(index);
                    for pane in group.followed {
                        self.ask_for(group.node.clone(), vec![pane], false);
                    }
                    return;
                }
                let delay = RETRY_DELAYS[group.failures.min(RETRY_DELAYS.len() - 1)];
                group.failures = group.failures.saturating_add(1);
                group.retry_at = Some(Instant::now() + delay);
                group.down = Some(down);
                applied.down.extend(group.streams());
            }
        }
    }

    /// Follow `followed`, which run on `node`, together.
    fn ask_for(&mut self, node: String, followed: Vec<Followed>, joins: bool) {
        self.groups.push(Group {
            node,
            followed,
            task: None,
            link: None,
            silent_since: None,
            down: None,
            failures: 0,
            retry_at: None,
            joins,
        });
        self.ask(self.groups.len() - 1);
    }

    /// Start asking the machine of the group at `index`.
    fn ask(&mut self, index: usize) {
        self.next_task += 1;
        let task = self.next_task;
        let group = &mut self.groups[index];
        group.retry_at = None;
        let asking = Asking {
            task,
            node: group.node.clone(),
            followed: group.followed.clone(),
            connector: Arc::clone(&self.connector),
            ingress: self.ingress.clone(),
            workspace: self.workspace.clone(),
            principal_id: self.principal_id.clone(),
            permits: Arc::clone(&self.asking),
            events: self.events_tx.clone(),
        };
        group.task = Some((task, OwnedTask::spawn(asking.run())));
    }
}

impl Group {
    fn streams(&self) -> impl Iterator<Item = AttachStreamId> + '_ {
        self.followed
            .iter()
            .map(|followed| followed.stream_id.clone())
    }

    fn follows(&self, stream_id: &AttachStreamId) -> bool {
        self.followed
            .iter()
            .any(|followed| followed.stream_id == *stream_id)
    }

    /// Give up the connection and ask the machine again: at once, unless the connection did not
    /// even last a moment.
    fn unlink(&mut self) {
        let now = Instant::now();
        self.task = None;
        self.silent_since = Some(now);
        let lasted = self
            .link
            .take()
            .is_some_and(|link| now.duration_since(link.since) >= RETRY_DELAYS[0]);
        self.retry_at = Some(if lasted { now } else { now + RETRY_DELAYS[0] });
    }
}

fn silent() -> Down {
    Down::Unreachable {
        reason: format!("no answer for {} seconds", SILENCE_LIMIT.as_secs()),
    }
}

fn unreachable(reason: impl std::fmt::Display) -> End {
    End::Failed {
        down: Down::Unreachable {
            reason: reason.to_string(),
        },
        moved: false,
    }
}

fn refused(reason: impl std::fmt::Display, moved: bool) -> End {
    End::Failed {
        down: Down::Refused {
            reason: reason.to_string(),
        },
        moved,
    }
}

const fn names_another_execution(error: &WorkerServiceError) -> bool {
    matches!(
        error,
        WorkerServiceError::NotFound { .. } | WorkerServiceError::StaleGeneration { .. }
    )
}

struct Asking {
    task: u64,
    node: String,
    followed: Vec<Followed>,
    connector: Arc<dyn AttachEndpointConnector>,
    ingress: Ingress,
    workspace: WorkspaceId,
    principal_id: String,
    permits: Arc<Semaphore>,
    events: mpsc::UnboundedSender<WorkerEvent>,
}

impl Asking {
    async fn run(mut self) {
        let asked = {
            let _asking = self.permits.clone().acquire_owned().await;
            let _ = self.events.send(WorkerEvent::Asking { task: self.task });
            switchy_async::time::timeout(ATTEMPT_LIMIT, self.connect())
                .await
                .unwrap_or_else(|_| {
                    Err(unreachable(format!(
                        "no answer within {} seconds",
                        ATTEMPT_LIMIT.as_secs()
                    )))
                })
        };
        let end = match asked {
            Ok((client, panes)) => {
                let task = self.task;
                if self
                    .events
                    .send(WorkerEvent::Following { task, panes })
                    .is_err()
                {
                    return;
                }
                self.pass_frames_on(client).await
            }
            Err(end) => end,
        };
        let _ = self.events.send(WorkerEvent::Ended {
            task: self.task,
            end,
        });
    }

    /// A connection to the machine, which pushes it the frames of the panes returned.
    async fn connect(
        &mut self,
    ) -> Result<
        (
            StreamingBmuxClient,
            BTreeMap<switchy_uuid::Uuid, AttachStreamId>,
        ),
        End,
    > {
        let routes = cluster_attach_state::client::routes(
            &mut self.ingress,
            self.workspace.clone(),
            self.principal_id.clone(),
            self.followed
                .iter()
                .map(|followed| followed.execution.clone())
                .collect(),
        )
        .await
        .map_err(unreachable)?
        .map_err(|error| match error {
            WorkerServiceError::Unavailable { reason } => unreachable(reason),
            error => refused(describe(&error), names_another_execution(&error)),
        })?;
        let (endpoint, targets) = route_plan(&self.node, &self.followed, routes)
            // The ingress knows the panes to run elsewhere, or answered for other ones.
            .map_err(|error| refused(error, true))?;
        let client = self
            .connector
            .connect(&endpoint, "bmux-cli-cluster-observe")
            .await
            .map_err(unreachable)?;
        let mut client = StreamingBmuxClient::from_client(client).map_err(unreachable)?;
        client.enable_event_push().await.map_err(unreachable)?;
        let observed = cluster_worker_stream::client::observe(
            &mut client,
            targets
                .iter()
                .map(|target: &ObserveTarget| target.authority.clone())
                .collect(),
            0,
        )
        .await
        .map_err(unreachable)?
        .map_err(|error| refused(describe(&error), names_another_execution(&error)))?;
        let panes = observed_panes(&targets, observed).map_err(|error| refused(error, false))?;
        Ok((client, panes))
    }

    /// Pass on the frames the machine pushes until its connection ends or it falls silent. A
    /// machine that sleeps closes nothing, so it is asked for signs of life.
    async fn pass_frames_on(&self, mut client: StreamingBmuxClient) -> End {
        let closed = |reason: String| End::Closed { reason };
        let (alive_tx, mut alive) = mpsc::unbounded_channel();
        let mut heartbeat_at = Instant::now() + HEARTBEAT_INTERVAL;
        let mut missed = 0;
        let mut awaited = None;
        loop {
            switchy_async::select! {
                event = client.event_receiver().recv() => {
                    let Some(event) = event else {
                        return closed(client
                            .disconnect_reason()
                            .unwrap_or_else(|| "the connection ended".to_string()));
                    };
                    missed = 0;
                    let bmux_client::ServerEvent::PluginBusEvent { kind, payload } = event else {
                        continue;
                    };
                    if kind != bmux_pane_runtime_plugin_api::FRAME_PUSH_KIND {
                        continue;
                    }
                    // Frames that cannot be read leave the replicas behind: a new connection is
                    // sent whole screens.
                    let Ok(batch) = bmux_ipc::decode::<AttachPaneFrames>(&payload) else {
                        return closed("its frames cannot be read".to_string());
                    };
                    let task = self.task;
                    if self
                        .events
                        .send(WorkerEvent::Frames { task, frames: batch.frames })
                        .is_err()
                    {
                        return closed("the attach ended".to_string());
                    }
                }
                answered = alive.recv() => {
                    awaited = None;
                    if answered == Some(true) {
                        missed = 0;
                    }
                }
                () = switchy_async::time::sleep_until(heartbeat_at) => {
                    heartbeat_at = Instant::now() + HEARTBEAT_INTERVAL;
                    missed += 1;
                    if missed > MISSED_HEARTBEATS {
                        return End::Silent;
                    }
                    if awaited.is_some() {
                        continue;
                    }
                    let sent = switchy_async::time::timeout(
                        SILENCE_LIMIT,
                        client.start_request(bmux_ipc::Request::Ping),
                    )
                    .await;
                    match sent {
                        Ok(Ok(reply)) => {
                            let alive = alive_tx.clone();
                            awaited = Some(OwnedTask::spawn(async move {
                                let _ = alive.send(reply.await.is_ok());
                            }));
                        }
                        Ok(Err(error)) => return closed(error.to_string()),
                        Err(_) => return End::Silent,
                    }
                }
            }
        }
    }
}

/// A worker's refusal, as its panes show it.
fn describe(error: &WorkerServiceError) -> String {
    match error {
        WorkerServiceError::NotFound { .. } => "it does not run this pane".to_string(),
        WorkerServiceError::StaleGeneration { .. } => {
            "it runs another generation of this pane".to_string()
        }
        WorkerServiceError::InvalidRequest { reason }
        | WorkerServiceError::LocalRuntime { reason }
        | WorkerServiceError::Unavailable { reason } => reason.clone(),
        error => format!("{error:?}"),
    }
}

#[cfg(test)]
impl Workers {
    /// Take `pane` as followed on `node`, without asking for it.
    pub fn link(&mut self, node: String, pane: Followed) {
        self.groups.push(Group {
            node,
            followed: vec![pane],
            task: None,
            link: Some(Link {
                panes: BTreeMap::new(),
                since: Instant::now(),
            }),
            silent_since: None,
            down: None,
            failures: 0,
            retry_at: None,
            joins: false,
        });
    }

    /// The machine asked for `stream_id` starts to push it, as `pane`, with the whole screen
    /// `encoded`.
    pub fn answer(&self, stream_id: &AttachStreamId, pane: switchy_uuid::Uuid, encoded: Vec<u8>) {
        let group = self.group_of(stream_id).expect("the stream is followed");
        let task = group.task.as_ref().expect("its machine is asked").0;
        let panes = BTreeMap::from([(pane, stream_id.clone())]);
        let frame = PaneFrame {
            pane_id: pane,
            sync_update_active: false,
            sync_updates_ended: 0,
            encoded,
            replay_markers: Vec::new(),
            clipboard_writes: Vec::new(),
        };
        for event in [
            WorkerEvent::Following { task, panes },
            WorkerEvent::Frames {
                task,
                frames: vec![frame],
            },
        ] {
            assert!(self.events_tx.send(event).is_ok(), "the session listens");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_client::AttachEndpointConnectFuture;
    use bmux_cluster_plugin_api::cluster_types::ExecutionId;

    #[derive(Debug)]
    struct NoConnector;

    impl AttachEndpointConnector for NoConnector {
        fn connect<'a>(
            &'a self,
            _target: &'a str,
            _client_name: &'static str,
        ) -> AttachEndpointConnectFuture<'a> {
            Box::pin(async { Err("no connector".to_string()) })
        }
    }

    fn pane(id: u128) -> Followed {
        let id = switchy_uuid::Uuid::from_u128(id);
        Followed {
            stream_id: AttachStreamId::new(format!("execution:{id}")).unwrap(),
            execution: ExecutionRef {
                execution_id: ExecutionId { value: id },
                generation: 1,
            },
        }
    }

    fn workers() -> (Workers, mpsc::UnboundedReceiver<String>) {
        let (ingress, asked) = Ingress::silent();
        let workers = Workers::new(
            Arc::new(NoConnector),
            ingress,
            WorkspaceId {
                value: switchy_uuid::Uuid::nil(),
            },
            "principal:test".to_string(),
        );
        (workers, asked)
    }

    fn task_of(workers: &Workers, pane: &Followed) -> u64 {
        let group = workers.group_of(&pane.stream_id).unwrap();
        group.task.as_ref().unwrap().0
    }

    #[switchy_async::test]
    async fn machines_are_asked_side_by_side_up_to_the_limit() {
        let (mut workers, mut asked) = workers();
        workers.follow(
            (0..MAX_ASKED_AT_ONCE as u128 + 4)
                .map(|id| (format!("node-{id}"), vec![pane(id)]))
                .collect(),
        );
        // None is answered, and still each of these is asked.
        for _ in 0..MAX_ASKED_AT_ONCE {
            assert_eq!(asked.recv().await.as_deref(), Some("routes"));
        }
        let more = switchy_async::time::timeout(Duration::from_millis(200), asked.recv()).await;
        assert!(more.is_err(), "more than the limit were asked: {more:?}");
    }

    /// More machines than are asked at once: one that still waits for its turn is not silent.
    #[switchy_async::test]
    async fn a_machine_is_silent_only_since_it_was_asked() {
        let (mut workers, _asked) = workers();
        workers.follow(
            (0..=MAX_ASKED_AT_ONCE as u128)
                .map(|id| (format!("node-{id}"), vec![pane(id)]))
                .collect(),
        );
        for _ in 0..MAX_ASKED_AT_ONCE {
            let event = workers.event().await;
            assert!(matches!(event, WorkerEvent::Asking { .. }));
            workers.apply(event);
        }
        let waiting = |workers: &Workers| {
            workers
                .groups
                .iter()
                .filter(|group| group.silent_since.is_none())
                .map(|group| group.node.clone())
                .collect::<Vec<_>>()
        };
        let [node] = waiting(&workers).try_into().unwrap();
        // The others are given up, which makes it its turn.
        workers.groups.retain(|group| group.node == node);
        let event = workers.event().await;
        workers.apply(event);
        assert_eq!(waiting(&workers), Vec::<String>::new());
    }

    #[switchy_async::test]
    async fn a_silent_machine_is_down_only_after_the_silence_limit() {
        let (mut workers, _asked) = workers();
        workers.follow(BTreeMap::from([("node".to_string(), vec![pane(1)])]));
        assert_eq!(workers.tick(), []);
        assert!(workers.down(&pane(1).stream_id).is_none());
        workers.groups[0].silent_since = Instant::now().checked_sub(SILENCE_LIMIT);
        assert_eq!(workers.tick(), [pane(1).stream_id]);
        assert_eq!(workers.down(&pane(1).stream_id), Some(&silent()));
        assert!(workers.tick().is_empty(), "it is reported once");
    }

    #[switchy_async::test]
    async fn a_refused_pane_does_not_hide_the_others_of_its_machine() {
        let (mut workers, _asked) = workers();
        workers.follow(BTreeMap::from([(
            "node".to_string(),
            vec![pane(1), pane(2)],
        )]));
        let refusal = || refused("it does not run this pane", true);
        let task = task_of(&workers, &pane(1));
        assert_eq!(task, task_of(&workers, &pane(2)));
        let applied = workers.apply(WorkerEvent::Ended {
            task,
            end: refusal(),
        });
        assert!(applied.moved);
        assert!(applied.down.is_empty(), "each is asked for by itself first");
        let (first, second) = (task_of(&workers, &pane(1)), task_of(&workers, &pane(2)));
        assert_ne!(first, second);

        workers.apply(WorkerEvent::Following {
            task: second,
            panes: BTreeMap::from([(switchy_uuid::Uuid::from_u128(20), pane(2).stream_id)]),
        });
        let applied = workers.apply(WorkerEvent::Ended {
            task: first,
            end: refusal(),
        });
        assert_eq!(applied.down, [pane(1).stream_id]);
        assert!(workers.down(&pane(1).stream_id).is_some());
        assert!(workers.down(&pane(2).stream_id).is_none());
        assert!(workers.linked(&pane(2).stream_id));
        assert!(
            workers.next_due().is_some(),
            "the refused one is asked again"
        );
    }

    /// The panes a machine shows after it refused one are followed over one connection again, and
    /// each over its own until that one is there.
    #[switchy_async::test]
    async fn accepted_panes_share_a_connection_again() {
        let (mut workers, _asked) = workers();
        let panes = [pane(1), pane(2), pane(3)];
        workers.follow(BTreeMap::from([("node".to_string(), panes.to_vec())]));
        let accept = |workers: &mut Workers, task: u64, panes: &[Followed]| {
            workers.apply(WorkerEvent::Following {
                task,
                panes: panes
                    .iter()
                    .map(|pane| {
                        let id = pane.execution.execution_id.value;
                        (id, pane.stream_id.clone())
                    })
                    .collect(),
            })
        };
        let refuse = |workers: &mut Workers, task: u64| {
            workers.apply(WorkerEvent::Ended {
                task,
                end: refused("it does not run this pane", false),
            })
        };
        let task = task_of(&workers, &panes[0]);
        refuse(&mut workers, task);
        let alone = [0, 1, 2].map(|index| task_of(&workers, &panes[index]));
        accept(&mut workers, alone[0], &panes[..1]);
        accept(&mut workers, alone[1], &panes[1..2]);
        workers.tick();
        assert_eq!(workers.groups.len(), 3, "the third may be shown too");
        refuse(&mut workers, alone[2]);

        workers.tick();
        let joining = |workers: &Workers| {
            let group = workers.groups.iter().find(|group| group.joins)?;
            Some(group.task.as_ref().unwrap().0)
        };
        // One that fails changes nothing, and is not tried again at once.
        let failing = joining(&workers).expect("they are joined");
        assert_eq!(refuse(&mut workers, failing).down, []);
        workers.tick();
        assert_eq!(joining(&workers), None);
        assert_eq!(task_of(&workers, &panes[0]), alone[0]);
        assert!(workers.linked(&panes[1].stream_id));

        workers.joined_at.clear();
        workers.tick();
        let joined = joining(&workers).expect("they are joined later");
        assert_eq!(task_of(&workers, &panes[0]), alone[0], "until it is there");
        let applied = accept(&mut workers, joined, &panes[..2]);
        assert_eq!(applied.following, [], "they were followed all the time");
        assert_eq!(workers.groups.len(), 2);
        for pane in &panes[..2] {
            assert_eq!(task_of(&workers, pane), joined);
            assert!(workers.linked(&pane.stream_id));
        }
        assert!(workers.down(&panes[2].stream_id).is_some());
        assert_eq!(workers.followed()["node"].len(), 3);
    }

    #[switchy_async::test]
    async fn new_panes_leave_followed_ones_alone() {
        let (mut workers, _asked) = workers();
        workers.follow(BTreeMap::from([("node".to_string(), vec![pane(1)])]));
        let task = task_of(&workers, &pane(1));
        workers.follow(BTreeMap::from([(
            "node".to_string(),
            vec![pane(1), pane(2)],
        )]));
        assert_eq!(task_of(&workers, &pane(1)), task);
        assert_ne!(task_of(&workers, &pane(2)), task);
        workers.follow(BTreeMap::from([("node".to_string(), vec![pane(2)])]));
        assert!(workers.group_of(&pane(1).stream_id).is_none());
        // What a dropped task still reports is not taken for another's.
        let applied = workers.apply(WorkerEvent::Ended {
            task,
            end: End::Silent,
        });
        assert_eq!(applied.down, []);
    }
}
