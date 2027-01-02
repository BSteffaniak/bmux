//! A cluster of real servers on this machine, formed as its users form one: `cluster create`,
//! then an `invite` and a `join` for each further machine.
use super::faults::{Faults, address};
use crate::harness::{Host, RemoteSettings, reserve_udp_port};
use crate::support::{HANG_GUARD, assert_success, combined_output};
use bmux_client::BmuxClient;
use bmux_cluster_plugin_api::cluster_types::{
    CommandId, ControlCommand, ControlCommandRequest, ControlResponse, ControlServiceError,
    ControlStateView, LogicalTabId,
};
use bmux_cluster_plugin_api::{
    cluster_control_command, cluster_control_command_v2, cluster_control_state_v2, cluster_query,
};
use std::io::{BufRead as _, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const PRINCIPAL: &str = "principal:five-voters";

/// One server, and the machine's number, by which faults name it.
pub struct Node {
    pub host: Host,
    pub faults: Faults,
    pub number: u8,
    pub name: String,
    pub id: String,
    /// The member whose invite it took; none for the founder.
    invited_by: Option<String>,
    pub running: bool,
}

/// How a client reaches one node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Door {
    pub number: u8,
    pub socket: PathBuf,
}

/// Runs `work` to its end on this thread.
pub fn block_on<T>(work: impl Future<Output = T>) -> T {
    switchy_async::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(work)
}

pub async fn connect(door: &Door, timeout: Duration) -> Result<BmuxClient, String> {
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(door.socket.clone());
    BmuxClient::connect(&endpoint, timeout, "five-voters")
        .await
        .map_err(|error| error.to_string())
}

#[must_use]
pub fn command(id: switchy_uuid::Uuid, request: ControlCommandRequest) -> ControlCommand {
    ControlCommand {
        schema_version: 1,
        principal_id: PRINCIPAL.to_string(),
        command_id: CommandId { value: id },
        // The leader dates commands.
        issued_at_unix_ms: 0,
        request,
    }
}

pub async fn mutate(
    client: &mut BmuxClient,
    command: ControlCommand,
) -> Result<Result<ControlResponse, ControlServiceError>, String> {
    cluster_control_command_v2::client::mutate(client, command)
        .await
        .map_err(|error| error.to_string())
}

/// The control state: confirmed by a quorum, or as this node last applied it.
pub async fn read(
    client: &mut BmuxClient,
    linearizable: bool,
) -> Result<Result<ControlStateView, ControlServiceError>, String> {
    if linearizable {
        cluster_control_state_v2::client::read_linearizable(client).await
    } else {
        cluster_control_state_v2::client::read_stale(client).await
    }
    .map_err(|error| error.to_string())
}

impl Node {
    #[must_use]
    pub fn start(name: &str, number: u8) -> Self {
        let mut faults = None;
        let settings = RemoteSettings {
            bind_addr: Some(SocketAddr::new(address(number), reserve_udp_port())),
            ..RemoteSettings::default()
        };
        let host = Host::start_prepared(name, settings, "", |env| {
            let switches = Faults::new(env.root());
            env.variables = switches.variables();
            env.log_level = Some("info");
            faults = Some(switches);
        });
        Self {
            host,
            faults: faults.expect("prepared before the server starts"),
            number,
            name: name.to_owned(),
            id: String::new(),
            invited_by: None,
            running: true,
        }
    }

    #[must_use]
    pub fn door(&self) -> Door {
        Door {
            number: self.number,
            socket: self.host.env.runtime_dir.join("server.sock"),
        }
    }

    pub fn kill(&mut self) {
        self.host.env.kill();
        self.running = false;
    }

    pub fn restart(&mut self) {
        self.host.env.start();
        self.running = true;
    }

    /// Stops the process where it is, or lets it go on.
    pub fn pause(&self, on: bool) {
        let pid = self.host.env.server_pid().expect("a running server");
        let signal = if on { libc::SIGSTOP } else { libc::SIGCONT };
        let pid = i32::try_from(pid).expect("a process id");
        // SAFETY: the server is this test's child and not reaped, so the id is still its own.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "signal the server");
    }

    fn diagnosis(&self) -> String {
        let output = self.host.env.server_output_and_logs();
        let mut lines = output
            .lines()
            .filter(|line| line.contains("bmux_cluster_plugin") || line.contains("panicked"))
            .collect::<Vec<_>>();
        // Several files have the same lines, which begin with the time.
        lines.sort_unstable();
        lines.dedup();
        // What failed and what came back may be long ago, behind repeated warnings.
        let (notable, others): (Vec<_>, Vec<_>) = lines
            .into_iter()
            .partition(|line| line.contains("ERROR") || line.contains("runs again"));
        let tail = |lines: &[&str]| lines[lines.len().saturating_sub(40)..].join("\n");
        format!(
            "--- {} ({}, running={}, {:?})\n{}\n...\n{}",
            self.name,
            self.id,
            self.running,
            self.faults.struck(),
            tail(&notable),
            tail(&others)
        )
    }

    fn identify(&mut self) {
        self.id = block_on(async {
            let mut client = connect(&self.door(), HANG_GUARD).await.expect("connect");
            cluster_query::client::identity(&mut client)
                .await
                .expect("read the node's identity")
                .node_id
        });
    }

    /// Whether a log of this server has a line with every part of `parts`.
    #[must_use]
    pub fn logged(&self, parts: &[&str]) -> usize {
        lines(&self.host.env.log_dir, parts)
    }
}

/// Everything in the files below `directory`.
fn contents(directory: &Path) -> Vec<u8> {
    let entries = std::fs::read_dir(directory).into_iter().flatten().flatten();
    entries
        .flat_map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => contents(&entry.path()),
            Ok(kind) if kind.is_file() => std::fs::read(entry.path()).unwrap_or_default(),
            _ => Vec::new(),
        })
        .collect()
}

fn lines(directory: &Path, parts: &[&str]) -> usize {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                return lines(&path, parts);
            }
            std::fs::read_to_string(&path).map_or(0, |log| {
                log.lines()
                    .filter(|line| parts.iter().all(|part| line.contains(part)))
                    .count()
            })
        })
        .sum()
}

/// The voters, and the machines that were voters once.
pub struct Cluster {
    pub nodes: Vec<Node>,
    label: String,
    started: usize,
    /// The codes that let the members in, which must stay secret.
    invites: Vec<String>,
}

impl Cluster {
    /// `voters` machines in one cluster.
    #[must_use]
    pub fn form(label: &str, voters: u8) -> Self {
        // Servers take a while to start, and do so at once.
        let mut nodes = std::thread::scope(|scope| {
            let starting = (1..=voters)
                .map(|number| {
                    let name = format!("{label}-{number}");
                    scope.spawn(move || Node::start(&name, number))
                })
                .collect::<Vec<_>>();
            starting
                .into_iter()
                .map(|node| node.join().expect("start a node"))
                .collect::<Vec<_>>()
        });
        nodes[0].host.ok(
            &["cluster", "create", label, "--node-name", &nodes[0].name],
            "create the cluster",
        );
        nodes[0].identify();
        let mut cluster = Self {
            started: nodes.len(),
            nodes: nodes.drain(..1).collect(),
            label: label.to_owned(),
            invites: Vec::new(),
        };
        for node in nodes {
            cluster.admit(node, 0);
        }
        cluster
    }

    /// Has `node` join by an invite of the running voter `issuer`.
    fn admit(&mut self, mut node: Node, issuer: usize) {
        let issuer = &self.nodes[issuer];
        let mut invite = issuer
            .host
            .env
            .command(&["cluster", "invite"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start cluster invite");
        let output = BufReader::new(invite.stdout.take().expect("invite stdout"));
        let (print, printed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                let _ = print.send(line);
            }
        });
        let mut lines = std::iter::from_fn(|| printed.recv_timeout(HANG_GUARD).ok());
        let code = lines.find_map(|line| {
            line.trim()
                .strip_prefix("bmux cluster join ")
                .map(str::to_owned)
        });
        let Some(code) = code else {
            let _ = invite.kill();
            let _ = invite.wait();
            panic!("the invite prints no join command\n{}", self.diagnosis());
        };
        let joined = node
            .host
            .run(&["cluster", "join", &code, "--node-name", &node.name]);
        if !joined.status.success() {
            let _ = invite.kill();
            let _ = invite.wait();
            panic!(
                "{} did not join by {}: {}\n{}\n{}",
                node.name,
                issuer.name,
                combined_output(&joined),
                node.diagnosis(),
                self.diagnosis()
            );
        }
        let rest = lines.collect::<Vec<_>>();
        // Its output ends with it, or it hangs and is ended here, which is no success.
        if printed.try_recv() != Err(std::sync::mpsc::TryRecvError::Disconnected) {
            let _ = invite.kill();
        }
        let ended = invite.wait().expect("the invite ends");
        assert!(ended.success(), "the invite failed: {rest:?}");
        node.identify();
        node.invited_by = Some(issuer.id.clone());
        self.nodes.push(node);
        self.invites.push(code);
    }

    pub fn running(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter().filter(|node| node.running)
    }

    #[must_use]
    pub fn doors(&self) -> Vec<Door> {
        self.running().map(Node::door).collect()
    }

    /// The members' ids, in the order of `nodes`.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.nodes.iter().map(|node| node.id.clone()).collect()
    }

    /// How many of the invite codes are in a file that a server keeps: a log or a store.
    #[must_use]
    pub fn leaked_invites(&self) -> usize {
        let kept = self
            .nodes
            .iter()
            .flat_map(|node| {
                let env = &node.host.env;
                [&env.log_dir, &env.state_dir, &env.data_dir]
                    .map(|directory| String::from_utf8_lossy(&contents(directory)).into_owned())
            })
            .collect::<Vec<_>>();
        let leaked = |code: &&String| kept.iter().any(|kept| kept.contains(code.as_str()));
        self.invites.iter().filter(leaked).count()
    }

    /// Cuts the links from the nodes of `from` to those of `to`, one way.
    pub fn cut(&self, from: &[usize], to: &[usize]) {
        for sender in from {
            for receiver in to {
                let receiver = self.nodes[*receiver].number;
                self.nodes[*sender].faults.cut(receiver, true);
            }
        }
    }

    pub fn heal(&self) {
        for node in &self.nodes {
            node.faults.heal();
        }
    }

    /// What each node answers to a command that a leader alone decides.
    fn ask_who_leads(&self) -> Vec<Result<(), String>> {
        std::thread::scope(|scope| {
            let asked = self.nodes.iter().map(|node| {
                let door = node.running.then(|| node.door());
                scope.spawn(move || {
                    let door = door.ok_or_else(|| "not running".to_owned())?;
                    block_on(leads(&door))
                })
            });
            let asked = asked.collect::<Vec<_>>();
            let answers = asked.into_iter().map(|node| node.join().expect("ask"));
            answers.collect()
        })
    }

    #[must_use]
    pub fn await_leader(&self) -> usize {
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let answers = self.ask_who_leads();
            if let Some(leader) = answers.iter().position(Result::is_ok) {
                return leader;
            }
            assert!(
                Instant::now() < deadline,
                "no leader: {answers:?}\n{}",
                self.diagnosis()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Takes `gone` out of the cluster and a new machine in. A voter that is not running is
    /// revoked at `another`; one that runs leaves.
    pub fn replace(&mut self, gone: usize, another: usize) {
        let another = self.nodes[another].id.clone();
        let old = self.nodes.remove(gone);
        if old.running {
            old.host.ok(&["cluster", "leave"], "leave the cluster");
        } else {
            let voter = self.nodes.iter().find(|node| node.id == another);
            let voter = voter.expect("another voter");
            let revoke = || voter.host.run(&["cluster", "member", "revoke", &old.id]);
            let deadline = Instant::now() + HANG_GUARD;
            let mut revoked = revoke();
            // Leaders that lost their terms, one after another, leave that to whoever asked.
            while String::from_utf8_lossy(&revoked.stderr).contains("run the revoke again")
                && Instant::now() < deadline
            {
                eprintln!(
                    "revoking again: {}",
                    String::from_utf8_lossy(&revoked.stderr)
                );
                revoked = revoke();
            }
            assert_success(&revoked, "revoke the dead voter");
            assert_success(&revoke(), "revoke it once more, which changes nothing");
        }
        drop(old);
        let taken = |number: &u8| !self.nodes.iter().any(|node| node.number == *number);
        let number = (1..super::faults::PEERS)
            .find(taken)
            .expect("a free machine number");
        self.started += 1;
        let name = format!("{}-{}", self.label, self.started);
        let node = Node::start(&name, number);
        // The leader must also admit whom another voter invited.
        let leader = self.await_leader();
        let issuer = (0..self.nodes.len()).find(|voter| *voter != leader);
        self.admit(node, issuer.expect("another voter"));
    }

    /// The nodes that may leave by themselves: `bmux cluster leave` needs the member that invited
    /// them, and never lets the founder go. Others can only be revoked.
    #[must_use]
    pub fn free_to_leave(&self) -> Vec<usize> {
        let is_member = |id: &String| self.nodes.iter().any(|node| node.id == *id);
        (0..self.nodes.len())
            .filter(|node| self.nodes[*node].invited_by.as_ref().is_some_and(is_member))
            .collect()
    }

    /// Waits until every running node has applied the same state, and returns it.
    #[must_use]
    pub fn converge(&self) -> ControlStateView {
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let states = block_on(self.applied());
            if let Ok(states) = &states
                && states.iter().all(|state| state == &states[0])
            {
                return states[0].clone();
            }
            assert!(
                Instant::now() < deadline,
                "the voters do not converge: {:?}\n{}",
                states.map(|states| states
                    .iter()
                    .map(|state| state.revision)
                    .collect::<Vec<_>>()),
                self.diagnosis()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The state of each running node, all at least as new as a linearizable read before.
    async fn applied(&self) -> Result<Vec<ControlStateView>, String> {
        let mut newest = 0;
        let mut states = Vec::new();
        for linearizable in [true, false] {
            for node in self.running() {
                let mut client = connect(&node.door(), Duration::from_secs(10)).await?;
                let state = read(&mut client, linearizable)
                    .await?
                    .map_err(|error| format!("{}: {error:?}", node.name))?;
                if linearizable {
                    newest = newest.max(state.revision);
                    break;
                }
                states.push(state);
            }
        }
        if states.iter().any(|state| state.revision < newest) {
            let revisions = states.iter().map(|state| state.revision);
            return Err(format!(
                "applied {:?} of {newest}",
                revisions.collect::<Vec<_>>()
            ));
        }
        Ok(states)
    }

    /// What each node logged last, for a failure.
    #[must_use]
    pub fn diagnosis(&self) -> String {
        let nodes = self.nodes.iter().map(Node::diagnosis);
        nodes.collect::<Vec<_>>().join("\n")
    }

    /// Stops every server.
    pub fn finish(mut self) {
        for node in &mut self.nodes {
            if !node.running {
                node.restart();
            }
            node.host.env.finish();
        }
    }
}

/// Whether the node behind `door` answers as the leader. The command changes nothing: the tab
/// it removes does not exist.
///
/// # Errors
/// What it answered instead.
async fn leads(door: &Door) -> Result<(), String> {
    let nothing = ControlCommandRequest::RemoveTab {
        tab_id: LogicalTabId {
            value: switchy_uuid::Uuid::new_v4(),
        },
        expected_workspace_revision: 0,
    };
    // A leader decides one command after another, and clients have asked it for others.
    let patience = Duration::from_secs(10);
    let asked = async {
        let mut client = connect(door, patience).await?;
        // Version 1 does not forward.
        cluster_control_command::client::mutate(
            &mut client,
            command(switchy_uuid::Uuid::new_v4(), nothing),
        )
        .await
        .map_err(|error| error.to_string())
    };
    match switchy_async::time::timeout(patience, asked).await {
        Err(_) => Err(format!("no answer in {patience:?}")),
        Ok(Err(error)) => Err(error),
        Ok(Ok(Ok(_) | Err(ControlServiceError::Rejected { .. }))) => Ok(()),
        Ok(Ok(Err(error))) => Err(format!("{error:?}")),
    }
}
