use super::*;
use crate::consensus_engine::{Config, Recovered};
use crate::consensus_model::{Entry, EntryPayload, HardState};
use std::collections::BTreeSet;
use switchy_thread::sync::Mutex;

fn node(id: u64) -> NodeId {
    NodeId::from(id)
}

/// Durable state shared with the test so a restart recovers exactly what was written.
#[derive(Debug, Clone, Default)]
struct Disk {
    hard_state: Option<HardState>,
    entries: Vec<Entry>,
    commit: Option<LogIdentity>,
    applied: Option<LogIdentity>,
    full: bool,
}

struct MemoryStorage(Arc<Mutex<Disk>>);

impl Storage for MemoryStorage {
    type View = Option<LogIdentity>;

    fn write(&mut self, write: &Write) -> io::Result<()> {
        let mut disk = self.0.lock().unwrap();
        if disk.full {
            return Err(io::ErrorKind::StorageFull.into());
        }
        if let Some(state) = write.hard_state {
            disk.hard_state = Some(state);
        }
        if let Some(from) = write.truncate_from {
            disk.entries.retain(|entry| entry.identity.index < from);
        }
        disk.entries.extend(write.entries.iter().cloned());
        if write.commit.is_some() {
            disk.commit = write.commit;
        }
        drop(disk);
        Ok(())
    }

    fn install_snapshot(
        &mut self,
        _: NodeId,
        _: LogIdentity,
        _: &StoredMembership,
    ) -> io::Result<()> {
        Err(io::Error::other("snapshots are not exercised here"))
    }

    fn apply(&mut self, through: LogIdentity) -> io::Result<Vec<(LogIdentity, Vec<u8>)>> {
        let mut disk = self.0.lock().unwrap();
        let from = disk.applied.map_or(0, |applied| applied.index.0 + 1);
        let outcomes = disk
            .entries
            .iter()
            .filter(|entry| (from..=through.index.0).contains(&entry.identity.index.0))
            .filter_map(|entry| match &entry.payload {
                EntryPayload::Application(bytes) => Some((entry.identity, bytes.clone())),
                _ => None,
            })
            .collect();
        disk.applied = Some(through);
        drop(disk);
        Ok(outcomes)
    }

    fn compact(&mut self) -> io::Result<Option<(LogIdentity, StoredMembership)>> {
        Ok(None)
    }

    fn snapshot(&mut self) -> io::Result<Option<SnapshotObject>> {
        Ok(None)
    }

    fn read(&mut self) -> io::Result<Self::View> {
        Ok(self.0.lock().unwrap().applied)
    }

    fn out_of_space(&self) -> bool {
        self.0.lock().unwrap().full
    }

    fn close(self) -> io::Result<()> {
        Ok(())
    }
}

type Nodes = Arc<Mutex<BTreeMap<NodeId, Arc<Driver<Option<LogIdentity>>>>>>;

struct MemoryTransport {
    local: NodeId,
    nodes: Nodes,
    down: Arc<Mutex<BTreeSet<NodeId>>>,
}

impl Transport for MemoryTransport {
    fn call(&self, to: NodeId, message: Message) -> Reply {
        let peer = self.nodes.lock().unwrap().get(&to).cloned();
        let down = self.down.lock().unwrap().clone();
        let local = self.local;
        Box::pin(async move {
            if down.contains(&local) || down.contains(&to) {
                return None;
            }
            peer?.request(local, message).await
        })
    }

    fn send_snapshot(&self, _: NodeId, _: Term, _: u64, _: SnapshotObject, _: Moved) -> Reply {
        Box::pin(async { None })
    }
}

fn founding(voters: &[u64]) -> Disk {
    let identity = LogIdentity {
        term: Term(0),
        leader: node(voters[0]),
        index: LogIndex(0),
    };
    let membership = Membership::new(
        vec![voters.iter().copied().map(node).collect()],
        voters
            .iter()
            .map(|id| (node(*id), format!("node-{id}")))
            .collect(),
    )
    .unwrap();
    Disk {
        hard_state: Some(HardState {
            term: Term(0),
            voted_for: None,
        }),
        entries: vec![Entry {
            identity,
            payload: EntryPayload::Membership(membership),
        }],
        commit: Some(identity),
        applied: None,
        full: false,
    }
}

struct Cluster {
    nodes: Nodes,
    disks: BTreeMap<NodeId, Arc<Mutex<Disk>>>,
    down: Arc<Mutex<BTreeSet<NodeId>>>,
}

impl Cluster {
    fn new(voters: &[u64]) -> Self {
        let cluster = Self {
            nodes: Arc::default(),
            disks: voters
                .iter()
                .map(|id| (node(*id), Arc::new(Mutex::new(founding(voters)))))
                .collect(),
            down: Arc::default(),
        };
        for id in voters {
            cluster.start(node(*id));
        }
        cluster
    }

    fn start(&self, id: NodeId) {
        let disk = self.disks[&id].lock().unwrap().clone();
        let (engine, effects) = Engine::recover(
            id,
            Config::default(),
            Recovered {
                hard_state: disk.hard_state.unwrap(),
                snapshot: None,
                entries: disk.entries,
                commit: disk.commit,
                applied: disk.applied,
            },
        )
        .unwrap();
        let mut state = u64::from_le_bytes(id.as_bytes()[24..].try_into().unwrap());
        let jitter: Jitter = Box::new(move |min, max| {
            // A per-node deterministic stream keeps tests reproducible.
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let span = u64::try_from(max.saturating_sub(min).as_millis().max(1)).unwrap_or(1);
            min + Duration::from_millis((state >> 33) % span)
        });
        let driver = Driver::start(
            engine,
            effects,
            MemoryStorage(self.disks[&id].clone()),
            Arc::new(MemoryTransport {
                local: id,
                nodes: self.nodes.clone(),
                down: self.down.clone(),
            }),
            jitter,
            DriverConfig::default(),
        );
        self.nodes.lock().unwrap().insert(id, Arc::new(driver));
    }

    fn driver(&self, id: NodeId) -> Arc<Driver<Option<LogIdentity>>> {
        self.nodes.lock().unwrap()[&id].clone()
    }

    /// A node outside `excluding` that leads and has committed in its term. Every live
    /// node learns of an elected leader, so one is watched for a leader, which is then
    /// watched until it commits in its term (or loses it, and the watch goes on).
    async fn leader(&self, excluding: &BTreeSet<NodeId>) -> NodeId {
        let observer = self
            .nodes
            .lock()
            .unwrap()
            .keys()
            .copied()
            .find(|id| !excluding.contains(id))
            .expect("a live node");
        let mut watched = self.driver(observer).watch();
        loop {
            let candidate = watched
                .wait_for(|status| status.leader.is_some_and(|id| !excluding.contains(&id)))
                .await
                .expect("the observer runs")
                .leader
                .expect("a leader");
            let leads = self
                .driver(candidate)
                .watch()
                .wait_for(|status| {
                    status.leader != Some(candidate)
                        || status
                            .commit
                            .is_some_and(|commit| commit.term == status.term)
                })
                .await
                .expect("the candidate runs")
                .leader
                == Some(candidate);
            if leads {
                return candidate;
            }
            // That leader lost its term: wait for the observer to hear of the next.
            watched.changed().await.expect("the observer runs");
        }
    }

    async fn stop(&self, id: NodeId) {
        self.down.lock().unwrap().insert(id);
        let driver = self.nodes.lock().unwrap().remove(&id).unwrap();
        if let Ok(driver) = Arc::try_unwrap(driver) {
            driver.shutdown().await;
        }
    }
}

#[switchy_async::test]
async fn three_drivers_elect_apply_and_read() {
    let cluster = Cluster::new(&[1, 2, 3]);
    let leader = cluster.leader(&BTreeSet::new()).await;
    let driver = cluster.driver(leader);
    assert_eq!(
        driver.propose(b"hello".to_vec()).await,
        Ok(b"hello".to_vec())
    );
    let applied = driver.read().await.unwrap().unwrap();
    assert!(applied.index.0 >= 2);
    let follower = [1, 2, 3]
        .map(node)
        .into_iter()
        .find(|id| *id != leader)
        .unwrap();
    assert!(matches!(
        cluster.driver(follower).propose(b"x".to_vec()).await,
        Err(ClientError::Rejected(Rejection::NotLeader { .. }))
    ));
}

#[switchy_async::test]
async fn failover_elects_a_new_leader_that_keeps_committed_writes() {
    let cluster = Cluster::new(&[1, 2, 3]);
    let first = cluster.leader(&BTreeSet::new()).await;
    cluster
        .driver(first)
        .propose(b"durable".to_vec())
        .await
        .unwrap();
    cluster.stop(first).await;
    let second = cluster.leader(&BTreeSet::from([first])).await;
    assert_ne!(first, second);
    let driver = cluster.driver(second);
    assert_eq!(
        driver.propose(b"after".to_vec()).await,
        Ok(b"after".to_vec())
    );
    let disk = cluster.disks[&second].lock().unwrap().clone();
    assert!(
        disk.entries
            .iter()
            .any(|entry| { entry.payload == EntryPayload::Application(b"durable".to_vec()) })
    );
}

#[switchy_async::test]
async fn restarted_node_recovers_its_durable_state_and_rejoins() {
    let cluster = Cluster::new(&[1, 2, 3]);
    let leader = cluster.leader(&BTreeSet::new()).await;
    cluster
        .driver(leader)
        .propose(b"one".to_vec())
        .await
        .unwrap();
    let follower = [1, 2, 3]
        .map(node)
        .into_iter()
        .find(|id| *id != leader)
        .unwrap();
    cluster.stop(follower).await;
    cluster
        .driver(leader)
        .propose(b"two".to_vec())
        .await
        .unwrap();
    cluster.down.lock().unwrap().remove(&follower);
    cluster.start(follower);
    let expected = cluster.driver(leader).status().commit;
    cluster
        .driver(follower)
        .watch()
        .wait_for(|status| status.commit == expected)
        .await
        .expect("the restarted follower catches up");
}

struct Unreachable;

impl Transport for Unreachable {
    fn call(&self, _: NodeId, _: Message) -> Reply {
        Box::pin(async { None })
    }

    fn send_snapshot(&self, _: NodeId, _: Term, _: u64, _: SnapshotObject, _: Moved) -> Reply {
        Box::pin(async { None })
    }
}

fn start_owned(
    path: &std::path::Path,
    local: NodeId,
) -> Driver<crate::control_state::ControlState> {
    start_owned_with(path, local, DriverConfig::default())
}

fn start_owned_with(
    path: &std::path::Path,
    local: NodeId,
    config: DriverConfig,
) -> Driver<crate::control_state::ControlState> {
    let mut store = crate::owned_vote_store::OwnedVoteStore::open(path, "owned-driver").unwrap();
    let recovered = store.recovered().unwrap();
    let (engine, effects) = Engine::recover(local, Config::default(), recovered).unwrap();
    let storage = crate::owned_vote_store::OwnedStorage::new(
        store,
        Box::new(|_, _| Err(io::Error::other("no staged snapshots in this test"))),
    );
    Driver::start(
        engine,
        effects,
        storage,
        Arc::new(Unreachable),
        Box::new(|min, _| min),
        config,
    )
}

async fn wait_leader<V: Send + Unpin + 'static>(driver: &Driver<V>, local: NodeId) {
    driver
        .watch()
        .wait_for(|status| {
            status.leader == Some(local) && status.commit.is_some_and(|c| c.term == status.term)
        })
        .await
        .expect("the single voter becomes leader");
}

#[switchy_async::test]
async fn owned_store_applies_reads_recovers_and_deduplicates() {
    use bmux_cluster_plugin_api::cluster_types::{
        CommandId, ControlCommand, ControlCommandRequest, WorkspaceId,
    };
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let path = root.path().join("owned.redb");
    let local = node(1);
    let membership = Membership::new(vec![vec![local]], vec![(local, String::new())]).unwrap();
    crate::owned_vote_store::OwnedVoteStore::bootstrap(&path, "owned-driver", local, membership)
        .unwrap()
        .close()
        .unwrap();
    let workspace = switchy_uuid::Uuid::from_u128(7);
    let command = crate::control_codec::encode_control_command(&ControlCommand {
        schema_version: 1,
        principal_id: "principal:test".into(),
        command_id: CommandId {
            value: switchy_uuid::Uuid::from_u128(9),
        },
        issued_at_unix_ms: 1,
        request: ControlCommandRequest::CreateWorkspace {
            workspace_id: WorkspaceId { value: workspace },
            name: Some("driven".into()),
        },
    });

    let driver = start_owned(&path, local);
    wait_leader(&driver, local).await;
    let first = driver.propose(command.clone()).await.unwrap();
    assert!(
        driver
            .read()
            .await
            .unwrap()
            .workspaces
            .contains_key(&workspace)
    );
    driver.shutdown().await;

    // Durable state survives restart, and retrying the same command id
    // returns the original outcome instead of applying it twice.
    let driver = start_owned(&path, local);
    wait_leader(&driver, local).await;
    assert!(
        driver
            .read()
            .await
            .unwrap()
            .workspaces
            .contains_key(&workspace)
    );
    assert_eq!(driver.propose(command).await.unwrap(), first);
    driver.shutdown().await;
}

fn create_workspace(command: u128, workspace: u128) -> Vec<u8> {
    use bmux_cluster_plugin_api::cluster_types::{
        CommandId, ControlCommand, ControlCommandRequest, WorkspaceId,
    };
    crate::control_codec::encode_control_command(&ControlCommand {
        schema_version: 1,
        principal_id: "principal:test".into(),
        command_id: CommandId {
            value: switchy_uuid::Uuid::from_u128(command),
        },
        issued_at_unix_ms: 1,
        request: ControlCommandRequest::CreateWorkspace {
            workspace_id: WorkspaceId {
                value: switchy_uuid::Uuid::from_u128(workspace),
            },
            name: None,
        },
    })
}

#[switchy_async::test]
async fn owned_driver_compacts_while_serving_and_recovers_from_the_snapshot() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let path = root.path().join("owned.redb");
    let local = node(1);
    let membership = Membership::new(vec![vec![local]], vec![(local, String::new())]).unwrap();
    crate::owned_vote_store::OwnedVoteStore::bootstrap(&path, "owned-driver", local, membership)
        .unwrap()
        .close()
        .unwrap();

    let driver = start_owned_with(
        &path,
        local,
        DriverConfig {
            compaction_interval: 4,
        },
    );
    wait_leader(&driver, local).await;
    let mut first = None;
    for index in 0..12 {
        let response = driver
            .propose(create_workspace(100 + index, 200 + index))
            .await
            .unwrap();
        first.get_or_insert(response);
    }
    assert_eq!(driver.read().await.unwrap().workspaces.len(), 12);
    let applied = driver.status().applied.unwrap();
    driver.shutdown().await;

    // Compaction ran under the driver: recovery starts from a snapshot and
    // retains only the suffix after it.
    let mut store = crate::owned_vote_store::OwnedVoteStore::open(&path, "owned-driver").unwrap();
    let recovered = store.recovered().unwrap();
    let (boundary, _) = recovered.snapshot.clone().unwrap();
    assert!(boundary.index.0 >= 4);
    assert!(boundary.index <= applied.index);
    assert_eq!(
        recovered
            .entries
            .first()
            .map(|entry| entry.identity.index.0),
        (boundary.index < applied.index).then_some(boundary.index.0 + 1)
    );
    assert_eq!(recovered.applied, Some(applied));
    store.close().unwrap();

    // Restart from the compacted store keeps the state and its dedup records.
    let driver = start_owned(&path, local);
    wait_leader(&driver, local).await;
    assert_eq!(driver.read().await.unwrap().workspaces.len(), 12);
    assert_eq!(
        driver.propose(create_workspace(100, 200)).await.unwrap(),
        first.unwrap()
    );
    driver.propose(create_workspace(150, 250)).await.unwrap();
    assert_eq!(driver.read().await.unwrap().workspaces.len(), 13);
    driver.shutdown().await;
}

#[switchy_async::test]
async fn a_node_whose_disk_was_full_says_so_and_a_new_one_goes_on() {
    let cluster = Cluster::new(&[1]);
    let id = cluster.leader(&BTreeSet::new()).await;
    let driver = cluster.driver(id);
    driver.propose(b"before".to_vec()).await.unwrap();
    let full = |full| cluster.disks[&id].lock().unwrap().full = full;

    full(true);
    assert!(matches!(
        driver.propose(b"lost".to_vec()).await,
        Err(ClientError::Stopped(_))
    ));
    let mut status = driver.watch();
    while status.changed().await.is_ok() {}
    let failure = status.borrow().failure.clone().expect("a reason");
    assert!(failure.out_of_space, "{failure:?}");

    full(false);
    drop(driver);
    cluster.stop(id).await;
    cluster.down.lock().unwrap().clear();
    cluster.start(id);
    cluster.leader(&BTreeSet::new()).await;
    let driver = cluster.driver(id);
    assert_eq!(
        driver.propose(b"after".to_vec()).await,
        Ok(b"after".to_vec())
    );
}

/// A command may be on its way while the node stops. Its caller must not wait for ever: it holds the
/// driver, without which the store is not released and no new node starts.
#[switchy_async::test]
async fn a_command_sent_while_the_node_stops_is_refused() {
    let cluster = Cluster::new(&[1]);
    let id = cluster.leader(&BTreeSet::new()).await;
    let driver = cluster.driver(id);
    let on_its_way = driver.commands.reserve().await.expect("the node runs");

    cluster.disks[&id].lock().unwrap().full = true;
    assert!(driver.propose(b"lost".to_vec()).await.is_err());
    driver.commands.closed().await;

    let (respond, receive) = oneshot::channel();
    on_its_way.send(Command::Read { respond });
    let answer = bmux_plugin_sdk::rt::time::timeout(Duration::from_secs(5), receive).await;
    assert!(answer.expect("the caller is told").is_err());
}
