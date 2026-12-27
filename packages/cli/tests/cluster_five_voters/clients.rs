//! Clients that write and read through every node while faults strike, and record what they saw.
use super::history::{Action, Key, Operation, Outcome, Register, WriteId};
use super::nodes::{Door, block_on, command, connect, mutate, read};
use bmux_client::BmuxClient;
use bmux_cluster_plugin_api::cluster_types::{
    ControlCommandError, ControlCommandRequest, ControlServiceError, ControlStateView, WorkspaceId,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

/// One request's time, after which the client asks the next node.
const ATTEMPT: Duration = Duration::from_secs(5);
/// How long a client keeps asking about one operation.
const PATIENCE: Duration = Duration::from_secs(60);
/// The registers the clients share: few, so that they compete.
pub const REGISTERS: usize = 4;

/// A generator whose draws one seed decides (xorshift64*).
#[derive(Clone, Debug)]
pub struct Draw(u64);

impl Draw {
    #[must_use]
    pub const fn new(seed: u64, stream: u64) -> Self {
        // Neighbouring seeds must not start alike, and zero is a fixed point.
        let mixed = (seed ^ stream.rotate_left(32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        Self(mixed ^ (mixed >> 29) | 1)
    }

    pub const fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16
    }

    /// A number below `end`.
    pub fn below(&mut self, end: usize) -> usize {
        usize::try_from(self.next() % end as u64).expect("below a usize")
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for last in (1..items.len()).rev() {
            items.swap(last, self.below(last + 1));
        }
    }
}

/// What all clients share.
pub struct Shared {
    start: Instant,
    workspaces: Vec<switchy_uuid::Uuid>,
    /// The nodes clients may ask now.
    doors: RwLock<Vec<Door>>,
    next: AtomicU64,
    history: Mutex<Vec<Operation>>,
    problems: Mutex<Vec<String>>,
}

fn name(id: WriteId) -> String {
    format!("write-{id}")
}

/// The registers of `state`.
///
/// # Errors
/// A workspace whose name no client can have given it.
fn registers(
    workspaces: &[switchy_uuid::Uuid],
    state: &ControlStateView,
) -> Result<BTreeMap<Key, Register>, String> {
    let mut registers = BTreeMap::new();
    for workspace in &state.workspaces {
        let id = workspace.workspace_id.value;
        let Some(key) = workspaces.iter().position(|known| *known == id) else {
            continue;
        };
        let value = workspace
            .name
            .as_deref()
            .and_then(|name| name.strip_prefix("write-")?.parse().ok())
            .ok_or_else(|| format!("register {key} is named {:?}", workspace.name))?;
        let revision = workspace.revision;
        registers.insert(key, Register { value, revision });
    }
    Ok(registers)
}

impl Shared {
    /// Creates the registers through `door`.
    #[must_use]
    pub fn create(door: &Door) -> Arc<Self> {
        let shared = Self {
            start: Instant::now(),
            workspaces: (0..REGISTERS)
                .map(|_| switchy_uuid::Uuid::new_v4())
                .collect(),
            doors: RwLock::new(vec![door.clone()]),
            next: AtomicU64::new(1),
            history: Mutex::default(),
            problems: Mutex::default(),
        };
        block_on(async {
            let mut client = connect(door, PATIENCE).await.expect("connect");
            for id in &shared.workspaces {
                let request = ControlCommandRequest::CreateWorkspace {
                    workspace_id: WorkspaceId { value: *id },
                    name: Some(name(shared.next.fetch_add(1, Ordering::SeqCst))),
                };
                mutate(&mut client, command(switchy_uuid::Uuid::new_v4(), request))
                    .await
                    .expect("ask for a register")
                    .expect("create a register");
            }
        });
        Arc::new(shared)
    }

    #[must_use]
    pub fn now(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_nanos()).expect("a short run")
    }

    pub fn open(&self, doors: Vec<Door>) {
        *self.doors.write().unwrap_or_else(PoisonError::into_inner) = doors;
    }

    /// The registers of a state every node has applied.
    #[must_use]
    pub fn settled(&self, state: &ControlStateView) -> BTreeMap<Key, Register> {
        registers(&self.workspaces, state).expect("values clients wrote")
    }

    fn record(&self, invoked: u64, action: Action) {
        let operation = Operation {
            invoked,
            completed: self.now(),
            action,
        };
        self.history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(operation);
    }

    fn problem(&self, problem: String) {
        self.problems
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(problem);
    }

    /// Takes what was recorded since the last call.
    ///
    /// # Errors
    /// Answers that are wrong whatever the history.
    pub fn take_history(&self) -> Result<Vec<Operation>, String> {
        let problems =
            std::mem::take(&mut *self.problems.lock().unwrap_or_else(PoisonError::into_inner));
        if !problems.is_empty() {
            return Err(problems.join("\n"));
        }
        Ok(std::mem::take(
            &mut *self.history.lock().unwrap_or_else(PoisonError::into_inner),
        ))
    }

    /// Acknowledged writes that began after `since`: when each began, and how long it took.
    #[must_use]
    pub fn acknowledged_since(&self, since: u64) -> Vec<(u64, Duration)> {
        self.history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|operation| {
                operation.invoked >= since
                    && matches!(
                        operation.action,
                        Action::Write {
                            outcome: Outcome::Applied(_),
                            ..
                        }
                    )
            })
            .map(|operation| {
                let took = Duration::from_nanos(operation.completed - operation.invoked);
                (operation.invoked, took)
            })
            .collect()
    }

    /// How many writes that began after `since` took an entry of the log: a refused one does too.
    #[must_use]
    pub fn decided_since(&self, since: u64) -> usize {
        self.history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|operation| operation.invoked >= since)
            .filter(|operation| match operation.action {
                Action::Write { outcome, .. } => outcome != Outcome::Unknown,
                _ => false,
            })
            .count()
    }

    /// The longest time between two acknowledged writes since the history was last taken.
    #[must_use]
    pub fn longest_silence(&self) -> Duration {
        let mut acknowledged = self
            .acknowledged_since(0)
            .into_iter()
            .map(|(invoked, took)| Duration::from_nanos(invoked) + took)
            .collect::<Vec<_>>();
        acknowledged.sort_unstable();
        acknowledged
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .max()
            .unwrap_or_default()
    }
}

/// One client's connection and what it knows.
struct Client {
    shared: Arc<Shared>,
    draw: Draw,
    /// Asked only this node, if given; otherwise the next one after a failure.
    only: Option<Door>,
    turn: usize,
    connection: Option<(Door, BmuxClient)>,
    revisions: BTreeMap<Key, u64>,
    /// An acknowledged write, to send once more.
    last: Option<(
        WriteId,
        bmux_cluster_plugin_api::cluster_types::ControlCommand,
    )>,
    patience: Duration,
}

impl Client {
    fn new(shared: &Arc<Shared>, seed: u64, stream: usize) -> Self {
        Self {
            shared: Arc::clone(shared),
            draw: Draw::new(seed, stream as u64 + 1),
            only: None,
            turn: stream,
            connection: None,
            revisions: BTreeMap::new(),
            last: None,
            patience: PATIENCE,
        }
    }

    /// The connection to this client's node, made anew if there is none.
    async fn connection(&mut self) -> Result<&mut BmuxClient, String> {
        let door = if let Some(door) = &self.only {
            door.clone()
        } else {
            let doors = self
                .shared
                .doors
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            doors[self.turn % doors.len()].clone()
        };
        if self
            .connection
            .as_ref()
            .is_none_or(|(connected, _)| *connected != door)
        {
            self.connection = None;
            let client = switchy_async::time::timeout(ATTEMPT, connect(&door, ATTEMPT))
                .await
                .map_err(|_| "no connection in time".to_owned())??;
            self.connection = Some((door, client));
        }
        Ok(&mut self.connection.as_mut().expect("connected above").1)
    }

    /// After a failure: another node, soon.
    async fn turn_away(&mut self) {
        self.connection = None;
        self.turn += 1;
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }

    /// Sends `sent` until a node says what became of it.
    async fn submit(
        &mut self,
        sent: &bmux_cluster_plugin_api::cluster_types::ControlCommand,
    ) -> Outcome {
        let until = Instant::now() + self.patience;
        while Instant::now() < until {
            let answer = match self.connection().await {
                Ok(client) => {
                    switchy_async::time::timeout(ATTEMPT, mutate(client, sent.clone())).await
                }
                Err(error) => Ok(Err(error)),
            };
            match answer {
                Ok(Ok(Ok(response))) => return Outcome::Applied(response.control_revision),
                Ok(Ok(Err(ControlServiceError::Rejected { error }))) => match error {
                    ControlCommandError::RevisionConflict { current, .. } => {
                        return Outcome::Conflict(current);
                    }
                    other => {
                        self.shared
                            .problem(format!("{:?} was refused: {other:?}", sent.request));
                        return Outcome::Unknown;
                    }
                },
                // Not submitted, or nobody knows: the same command asks both.
                Ok(Ok(Err(_)) | Err(_)) | Err(_) => self.turn_away().await,
            }
        }
        Outcome::Unknown
    }

    async fn write(&mut self) -> Outcome {
        let key = self.draw.below(REGISTERS);
        let expected = self.revisions.get(&key).copied().unwrap_or_default();
        let id = self.shared.next.fetch_add(1, Ordering::SeqCst);
        let sent = command(
            switchy_uuid::Uuid::new_v4(),
            ControlCommandRequest::RenameWorkspace {
                workspace_id: WorkspaceId {
                    value: self.shared.workspaces[key],
                },
                expected_revision: expected,
                name: Some(name(id)),
            },
        );
        let invoked = self.shared.now();
        let outcome = self.submit(&sent).await;
        self.shared.record(
            invoked,
            Action::Write {
                id,
                key,
                expected,
                outcome,
            },
        );
        match outcome {
            Outcome::Applied(revision) => {
                self.revisions.insert(key, revision);
                self.last = Some((id, sent));
            }
            Outcome::Conflict(revision) => {
                self.revisions.insert(key, revision);
            }
            Outcome::Unknown => {}
        }
        outcome
    }

    /// Sends an acknowledged write again, as a client does whose answer was lost, elsewhere.
    async fn repeat(&mut self) {
        let Some((id, sent)) = self.last.take() else {
            return;
        };
        self.turn += 1;
        let invoked = self.shared.now();
        let outcome = self.submit(&sent).await;
        self.shared.record(invoked, Action::Repeat { id, outcome });
    }

    async fn read(&mut self, linearizable: bool) -> bool {
        let invoked = self.shared.now();
        let until = Instant::now() + self.patience;
        while Instant::now() < until {
            let answer = match self.connection().await {
                Ok(client) => {
                    switchy_async::time::timeout(ATTEMPT, read(client, linearizable)).await
                }
                Err(error) => Ok(Err(error)),
            };
            let Ok(Ok(Ok(state))) = answer else {
                self.turn_away().await;
                continue;
            };
            match registers(&self.shared.workspaces, &state) {
                Ok(registers) => {
                    if linearizable {
                        self.revisions = registers
                            .iter()
                            .map(|(key, register)| (*key, register.revision))
                            .collect();
                    }
                    self.shared.record(
                        invoked,
                        Action::Read {
                            revision: state.revision,
                            registers,
                            linearizable,
                        },
                    );
                }
                Err(problem) => self.shared.problem(problem),
            }
            return true;
        }
        false
    }

    async fn run(mut self, stop: Arc<AtomicBool>) {
        while !stop.load(Ordering::SeqCst) {
            match self.draw.below(10) {
                0 => self.repeat().await,
                1 => {
                    self.read(false).await;
                }
                2..=3 => {
                    self.read(true).await;
                }
                _ => {
                    self.write().await;
                }
            }
            let pause = 1 + self.draw.below(20) as u64;
            switchy_async::time::sleep(Duration::from_millis(pause)).await;
        }
    }
}

/// Clients at work, one for each node at first.
pub struct Clients {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Clients {
    #[must_use]
    pub fn start(shared: &Arc<Shared>, count: usize, seed: u64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let threads = (0..count)
            .map(|stream| {
                let client = Client::new(shared, seed, stream);
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || block_on(client.run(stop)))
            })
            .collect();
        Self { stop, threads }
    }

    /// Stops the clients once each has finished its operation.
    pub fn finish(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for thread in self.threads.drain(..) {
            thread.join().expect("a client");
        }
    }
}

impl Drop for Clients {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Whether the node behind `door`, asked alone for `patience`, decides a write (it takes a quorum
/// to refuse one too), and whether it serves a linearizable read.
#[must_use]
pub fn served_alone(shared: &Arc<Shared>, door: &Door, patience: Duration) -> (bool, bool) {
    let probe = || {
        let mut client = Client::new(shared, 0, 0);
        client.only = Some(door.clone());
        client.patience = patience;
        client
    };
    std::thread::scope(|scope| {
        let write = scope.spawn(|| {
            let mut client = probe();
            block_on(client.write()) != Outcome::Unknown
        });
        let read = scope.spawn(|| block_on(probe().read(true)));
        (write.join().expect("write"), read.join().expect("read"))
    })
}
