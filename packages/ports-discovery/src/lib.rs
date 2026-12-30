#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Which TCP ports a process tree listens on.
//!
//! A pane's shell starts a dev server, which may start a worker that does
//! the listening; the port belongs to the pane all the same. [`Snapshot`]
//! reads every listening TCP socket on the machine with its owning process,
//! and the process tree, once; [`Snapshot::under`] then answers for any
//! number of roots (one per pane) without reading the system again.
//!
//! [`Snapshot::read_trees`] reads only the given trees: on macOS (`libproc`)
//! and Linux (`/proc`) it walks each tree from its root and lists just those
//! processes' sockets, so its cost follows the panes, not the machine.
//! Elsewhere it reads everything, as [`Snapshot::read`] always does. Both are
//! synchronous, so callers run them off their async workers, when something
//! happened (a command started in a pane) rather than on a timer.
//!
//! A server that listens on both `0.0.0.0:3000` and `[::]:3000` is one
//! [`Found`] port: the IPv4 address wins, since every client can reach it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;

pub mod launch;
#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

/// The most processes [`Snapshot::read_trees`] follows, so a fork bomb in a
/// pane cannot make one lookup unbounded.
pub const MAX_TREE_PROCESSES: usize = 4096;

/// A listening TCP socket and the process that owns it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Listening {
    pub pid: u32,
    pub address: SocketAddr,
}

/// The environment variable naming the app a process serves (`bmux ports
/// run --name` sets it). Inherited, so a server's helpers carry it too.
pub const NAME_VARIABLE: &str = "BMUX_PORT_NAME";

/// A process's place in the tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Process {
    parent: Option<u32>,
    command: Option<String>,
    directory: Option<PathBuf>,
    name: Option<String>,
}

/// A port found in the tree of one root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// The root whose tree the listening process is in.
    pub root: u32,
    /// The listening process.
    pub pid: u32,
    pub address: SocketAddr,
    /// The listening process's command line, when the system shows it.
    pub command: Option<String>,
    /// The listening process's working directory, when the system shows it:
    /// usually the project the app serves.
    pub directory: Option<PathBuf>,
    /// The name the listening process asks for in [`NAME_VARIABLE`], when
    /// the system shows its environment.
    pub name: Option<String>,
}

/// Every listening TCP socket and the process tree, read at one moment.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    listening: Vec<Listening>,
    processes: HashMap<u32, Process>,
}

/// Why the system could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not list listening sockets: {}", self.0)
    }
}

impl std::error::Error for Error {}

impl Snapshot {
    /// Read the machine's listening TCP sockets and process tree.
    ///
    /// # Errors
    ///
    /// Fails when the system's socket table or process table can't be read.
    pub fn read() -> Result<Self, Error> {
        let listening = listeners::get_all()
            .map_err(|error| Error(error.to_string()))?
            .into_iter()
            .filter(|listener| {
                listener.protocol == listeners::Protocol::TCP
                    && listener.state == listeners::SocketState::Listen
            })
            .map(|listener| Listening {
                pid: listener.process.pid,
                address: listener.socket,
            })
            .collect();
        let mut system =
            sysinfo::System::new().map_err(|error| Error(format!("process table: {error}")))?;
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            sysinfo::ProcessRefreshKind::nothing()
                .with_cmd(sysinfo::UpdateKind::OnlyIfNotSet)
                .with_cwd(sysinfo::UpdateKind::OnlyIfNotSet)
                .with_environ(sysinfo::UpdateKind::OnlyIfNotSet),
        );
        let processes = system
            .processes()
            .iter()
            .map(|(pid, process)| {
                (
                    pid.as_u32(),
                    Process {
                        parent: process.parent().map(sysinfo::Pid::as_u32),
                        command: command_line(process),
                        directory: process.cwd().map(std::path::Path::to_path_buf),
                        name: asked_name(process),
                    },
                )
            })
            .collect();
        Ok(Self {
            listening,
            processes,
        })
    }

    /// Read the trees rooted at `roots`: their processes and the listening
    /// TCP sockets those hold, with the command line and working directory of
    /// each process that listens. At most [`MAX_TREE_PROCESSES`] processes are followed.
    ///
    /// # Errors
    ///
    /// Fails when the process table can't be read; on systems without a
    /// per-process lookup, also when the socket table can't be.
    pub fn read_trees(roots: &[u32]) -> Result<Self, Error> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let mut parents: HashMap<u32, Option<u32>> = HashMap::new();
            let mut pending: Vec<u32> = roots.to_vec();
            for root in roots {
                parents.insert(*root, None);
            }
            while let Some(pid) = pending.pop() {
                if parents.len() >= MAX_TREE_PROCESSES {
                    break;
                }
                #[cfg(target_os = "macos")]
                let children = macos::children(pid);
                #[cfg(target_os = "linux")]
                let children = linux::children(pid);
                for child in children {
                    if let std::collections::hash_map::Entry::Vacant(entry) = parents.entry(child) {
                        entry.insert(Some(pid));
                        pending.push(child);
                    }
                }
            }
            #[cfg(target_os = "linux")]
            let table = linux::listening_table();
            let listening: Vec<Listening> = parents
                .keys()
                .flat_map(|&pid| {
                    #[cfg(target_os = "macos")]
                    return macos::listening(pid);
                    #[cfg(target_os = "linux")]
                    return linux::listening(pid, &table);
                })
                .collect();
            // Only what listens is described: mostly nothing does.
            let mut pids: Vec<sysinfo::Pid> = listening
                .iter()
                .map(|listening| sysinfo::Pid::from_u32(listening.pid))
                .collect();
            pids.sort_unstable();
            pids.dedup();
            let mut system =
                sysinfo::System::new().map_err(|error| Error(format!("process table: {error}")))?;
            if !pids.is_empty() {
                system.refresh_processes_specifics(
                    sysinfo::ProcessesToUpdate::Some(&pids),
                    true,
                    sysinfo::ProcessRefreshKind::nothing()
                        .with_cmd(sysinfo::UpdateKind::OnlyIfNotSet)
                        .with_cwd(sysinfo::UpdateKind::OnlyIfNotSet)
                        .with_environ(sysinfo::UpdateKind::OnlyIfNotSet),
                );
            }
            let processes = parents
                .into_iter()
                .map(|(pid, parent)| {
                    let process = system.process(sysinfo::Pid::from_u32(pid));
                    (
                        pid,
                        Process {
                            parent,
                            command: process.and_then(command_line),
                            directory: process
                                .and_then(sysinfo::Process::cwd)
                                .map(std::path::Path::to_path_buf),
                            name: process.and_then(asked_name),
                        },
                    )
                })
                .collect();
            Ok(Self {
                listening,
                processes,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = roots;
            Self::read()
        }
    }

    /// A snapshot of the given sockets and `(pid, parent, command)` processes,
    /// for callers that read the system some other way (and for tests).
    #[must_use]
    pub fn from_parts(
        listening: Vec<Listening>,
        processes: impl IntoIterator<Item = (u32, Option<u32>, Option<String>)>,
    ) -> Self {
        Self {
            listening,
            processes: processes
                .into_iter()
                .map(|(pid, parent, command)| {
                    (
                        pid,
                        Process {
                            parent,
                            command,
                            directory: None,
                            name: None,
                        },
                    )
                })
                .collect(),
        }
    }

    /// The ports listened on by each root's process or any descendant of it,
    /// one per root and port, sorted by root then port.
    ///
    /// A process in the trees of two roots (one root started inside another's
    /// tree) counts for the nearest root.
    #[must_use]
    pub fn under(&self, roots: &[u32]) -> Vec<Found> {
        let roots: HashSet<u32> = roots.iter().copied().collect();
        let mut found: BTreeMap<(u32, u16), Found> = BTreeMap::new();
        for listening in &self.listening {
            let Some(root) = self.nearest_root(listening.pid, &roots) else {
                continue;
            };
            let process = self.processes.get(&listening.pid);
            let candidate = Found {
                root,
                pid: listening.pid,
                address: listening.address,
                command: process.and_then(|process| process.command.clone()),
                directory: process.and_then(|process| process.directory.clone()),
                name: process.and_then(|process| process.name.clone()),
            };
            found
                .entry((root, listening.address.port()))
                .and_modify(|kept| {
                    if prefer(&candidate.address, &kept.address) {
                        *kept = candidate.clone();
                    }
                })
                .or_insert(candidate);
        }
        found.into_values().collect()
    }

    /// Every port listened on by a process that asks for a name in
    /// [`NAME_VARIABLE`], one per process and port, sorted by name then
    /// port: what a machine without panes to watch can name (each is its
    /// own root).
    #[must_use]
    pub fn named(&self) -> Vec<Found> {
        let mut found: BTreeMap<(String, u32, u16), Found> = BTreeMap::new();
        for listening in &self.listening {
            let Some(process) = self.processes.get(&listening.pid) else {
                continue;
            };
            let Some(name) = process.name.clone() else {
                continue;
            };
            let candidate = Found {
                root: listening.pid,
                pid: listening.pid,
                address: listening.address,
                command: process.command.clone(),
                directory: process.directory.clone(),
                name: Some(name.clone()),
            };
            found
                .entry((name, listening.pid, listening.address.port()))
                .and_modify(|kept| {
                    if prefer(&candidate.address, &kept.address) {
                        *kept = candidate.clone();
                    }
                })
                .or_insert(candidate);
        }
        found.into_values().collect()
    }

    /// The closest of `roots` at or above `pid` in the tree.
    /// The roots whose trees run anything besides the root itself: a pane
    /// whose shell started a command, in the foreground or the background,
    /// which may still be about to listen.
    #[must_use]
    pub fn busy(&self, roots: &[u32]) -> HashSet<u32> {
        let roots: HashSet<u32> = roots.iter().copied().collect();
        self.processes
            .keys()
            .filter(|pid| !roots.contains(pid))
            .filter_map(|&pid| self.nearest_root(pid, &roots))
            .collect()
    }

    fn nearest_root(&self, pid: u32, roots: &HashSet<u32>) -> Option<u32> {
        let mut current = pid;
        // Bounded by the number of processes, so a parent cycle (pid reuse
        // between reads) cannot loop forever.
        for _ in 0..=self.processes.len() {
            if roots.contains(&current) {
                return Some(current);
            }
            current = self.processes.get(&current)?.parent?;
        }
        None
    }
}

/// This machine's addresses on the networks it is on: IPv4 addresses of its
/// interfaces that aren't loopback or link-local, private ones first. What
/// other devices on a LAN reach it at.
#[must_use]
pub fn lan_addresses() -> Vec<std::net::Ipv4Addr> {
    let Ok(networks) = sysinfo::Networks::new_with_refreshed_list() else {
        return Vec::new();
    };
    let mut addresses: Vec<std::net::Ipv4Addr> = networks
        .values()
        .flat_map(sysinfo::NetworkData::ip_networks)
        .filter_map(|network| match network.addr {
            std::net::IpAddr::V4(address) => Some(address),
            std::net::IpAddr::V6(_) => None,
        })
        .filter(|address| {
            !address.is_loopback() && !address.is_link_local() && !address.is_unspecified()
        })
        .collect();
    addresses.sort_by_key(|address| (!address.is_private(), *address));
    addresses.dedup();
    addresses
}

/// This machine's host name, as the operating system reports it.
#[must_use]
pub fn host_name() -> Option<String> {
    sysinfo::System::host_name()
        .ok()
        .filter(|name| !name.is_empty())
}

/// The value of [`NAME_VARIABLE`] in a process's environment.
fn asked_name(process: &sysinfo::Process) -> Option<String> {
    let prefix = format!("{NAME_VARIABLE}=");
    process.environ().iter().find_map(|entry| {
        entry
            .to_str()?
            .strip_prefix(&prefix)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    })
}

/// A process's command line, its arguments joined by spaces.
fn command_line(process: &sysinfo::Process) -> Option<String> {
    let command = process
        .cmd()
        .iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    (!command.is_empty()).then_some(command)
}

/// Whether `candidate` is a better address than `kept` for the same port:
/// IPv4 over IPv6, then a wildcard over a specific address.
const fn prefer(candidate: &SocketAddr, kept: &SocketAddr) -> bool {
    match (candidate, kept) {
        (SocketAddr::V4(_), SocketAddr::V6(_)) => true,
        (SocketAddr::V6(_), SocketAddr::V4(_)) => false,
        _ => candidate.ip().is_unspecified() && !kept.ip().is_unspecified(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A listening child's asked-for name is read from its environment.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_listener_asks_for_its_name_through_the_environment() {
        let Ok(mut child) = std::process::Command::new("python3")
            .args([
                "-c",
                "import socket, time\ns = socket.socket()\ns.bind(('127.0.0.1', 0))\ns.listen()\nprint('ready', flush=True)\ntime.sleep(30)",
            ])
            .env(NAME_VARIABLE, "named-app")
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            // No python3 here: nothing to listen with.
            return;
        };
        let mut ready = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.take().unwrap()),
            &mut ready,
        )
        .unwrap();
        let own = std::process::id();
        let found = Snapshot::read_trees(&[own]).unwrap().under(&[own]);
        let named = Snapshot::read().unwrap().named();
        child.kill().unwrap();
        child.wait().unwrap();
        let app = found
            .iter()
            .find(|found| found.pid == child.id())
            .unwrap_or_else(|| panic!("the child's port wasn't found: {found:?}"));
        assert_eq!(app.name.as_deref(), Some("named-app"));
        // A machine-wide read finds it by its name alone.
        assert!(
            named
                .iter()
                .any(|found| found.pid == child.id() && found.name.as_deref() == Some("named-app")),
            "{named:?}"
        );
    }

    fn listening(pid: u32, address: &str) -> Listening {
        Listening {
            pid,
            address: address.parse().unwrap(),
        }
    }

    fn tree() -> Snapshot {
        // 10: a pane's shell -> 11 npm -> 12 node (listens 3000 on v4 and v6)
        // 20: another pane's shell -> 21 python (listens 8000)
        //                         -> 22 a nested shell, itself a root
        //                            -> 23 listens 9000
        // 30: outside any pane (listens 5432)
        Snapshot::from_parts(
            vec![
                listening(12, "[::]:3000"),
                listening(12, "0.0.0.0:3000"),
                listening(21, "127.0.0.1:8000"),
                listening(23, "127.0.0.1:9000"),
                listening(30, "127.0.0.1:5432"),
            ],
            [
                (10, Some(1), Some("zsh".into())),
                (11, Some(10), Some("npm run dev".into())),
                (12, Some(11), Some("node vite".into())),
                (20, Some(1), Some("zsh".into())),
                (21, Some(20), Some("python -m http.server".into())),
                (22, Some(20), Some("bash".into())),
                (23, Some(22), None),
                (30, Some(1), Some("postgres".into())),
            ],
        )
    }

    #[test]
    fn ports_belong_to_the_nearest_root_in_their_tree() {
        let found = tree().under(&[10, 20, 22]);
        let summary: Vec<_> = found
            .iter()
            .map(|found| (found.root, found.pid, found.address.to_string()))
            .collect();
        assert_eq!(
            summary,
            [
                (10, 12, "0.0.0.0:3000".to_owned()),
                (20, 21, "127.0.0.1:8000".to_owned()),
                (22, 23, "127.0.0.1:9000".to_owned()),
            ]
        );
        assert_eq!(found[0].command.as_deref(), Some("node vite"));
        assert_eq!(found[2].command, None);
        assert_eq!(found[0].directory, None);
    }

    #[test]
    fn processes_outside_every_root_are_left_out() {
        assert_eq!(tree().under(&[]), []);
        assert_eq!(tree().under(&[99]), []);
        // A root that is itself the listener counts.
        let found = tree().under(&[30]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].pid, 30);
    }

    #[test]
    fn roots_running_something_besides_themselves_are_busy() {
        let busy = tree().busy(&[10, 20, 22, 30, 99]);
        // 22 is a root of its own, so it doesn't make 20 busy; 21 does.
        assert_eq!(busy, HashSet::from([10, 20, 22]));
        // A shell alone at its prompt runs nothing.
        let idle = Snapshot::from_parts(Vec::new(), [(10, Some(1), Some("zsh".into()))]);
        assert!(idle.busy(&[10]).is_empty());
    }

    #[test]
    fn a_parent_cycle_ends() {
        let snapshot = Snapshot::from_parts(
            vec![listening(2, "127.0.0.1:1")],
            [(2, Some(3), None), (3, Some(2), None)],
        );
        assert_eq!(snapshot.under(&[7]), []);
    }

    #[test]
    fn a_tree_read_finds_its_listeners_and_not_others() {
        // A child listening on a port, under this test process.
        let mut child = std::process::Command::new("python3")
            .args(["-c", "import socket,time\ns=socket.socket()\ns.bind(('127.0.0.1',0))\ns.listen()\nprint(s.getsockname()[1],flush=True)\ntime.sleep(30)"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.as_mut().unwrap()),
            &mut line,
        )
        .unwrap();
        let port: u16 = line.trim().parse().unwrap();
        // A tree of its own beside this one: a childless process.
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let ours = std::process::id();
        let both = Snapshot::read_trees(&[ours, other.id()]);
        let alone = Snapshot::read_trees(&[other.id()]);
        for process in [&mut child, &mut other] {
            process.kill().unwrap();
            process.wait().unwrap();
        }
        let found = both.unwrap().under(&[ours, other.id()]);
        let theirs = found
            .iter()
            .find(|found| found.address.port() == port)
            .unwrap_or_else(|| panic!("{port} not in {found:?}"));
        assert_eq!(theirs.root, ours);
        assert_eq!(theirs.pid, child.id());
        assert!(
            theirs
                .command
                .as_deref()
                .unwrap_or_default()
                .starts_with("python3")
        );
        assert_eq!(theirs.directory, std::env::current_dir().ok());
        // The other tree sees none of it.
        assert_eq!(alone.unwrap().under(&[ours, other.id()]), []);
    }

    #[test]
    fn this_machine_can_be_read_and_a_fresh_listener_found() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let snapshot = Snapshot::read().unwrap();
        let found = snapshot.under(&[std::process::id()]);
        assert!(
            found
                .iter()
                .any(|found| found.address.port() == port && found.pid == std::process::id()),
            "{found:?}"
        );
        let ours = found
            .iter()
            .find(|found| found.address.port() == port)
            .unwrap();
        assert_eq!(ours.directory, std::env::current_dir().ok());
    }
}
