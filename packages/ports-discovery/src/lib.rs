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
//! Reading is synchronous and touches every process (`/proc` on Linux,
//! `libproc` on macOS, the IP helper on Windows), so callers run it off
//! their async workers and rescan when something changes (a pane started a
//! job) rather than in a tight loop.
//!
//! A server that listens on both `0.0.0.0:3000` and `[::]:3000` is one
//! [`Found`] port: the IPv4 address wins, since every client can reach it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;

/// A listening TCP socket and the process that owns it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Listening {
    pub pid: u32,
    pub address: SocketAddr,
}

/// A process's place in the tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Process {
    parent: Option<u32>,
    command: Option<String>,
    directory: Option<PathBuf>,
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
                .with_cwd(sysinfo::UpdateKind::OnlyIfNotSet),
        );
        let processes = system
            .processes()
            .iter()
            .map(|(pid, process)| {
                let command = process
                    .cmd()
                    .iter()
                    .map(|part| part.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ");
                (
                    pid.as_u32(),
                    Process {
                        parent: process.parent().map(sysinfo::Pid::as_u32),
                        command: (!command.is_empty()).then_some(command),
                        directory: process.cwd().map(std::path::Path::to_path_buf),
                    },
                )
            })
            .collect();
        Ok(Self {
            listening,
            processes,
        })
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

    /// The closest of `roots` at or above `pid` in the tree.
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
    fn a_parent_cycle_ends() {
        let snapshot = Snapshot::from_parts(
            vec![listening(2, "127.0.0.1:1")],
            [(2, Some(3), None), (3, Some(2), None)],
        );
        assert_eq!(snapshot.under(&[7]), []);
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
        let ours = found.iter().find(|found| found.address.port() == port).unwrap();
        assert_eq!(ours.directory, std::env::current_dir().ok());
    }
}
