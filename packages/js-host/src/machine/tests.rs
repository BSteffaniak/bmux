//! That nothing gets past the permissions.
#![allow(clippy::disallowed_methods)] // One test reads the sources.
#![allow(clippy::disallowed_types)] // Sockets that others would send.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use bmux_js_resolve::FileKind;

use super::datagrams::{Berth, Datagrams, Group, Options, Setting};
use super::files::{Change, Copy, Flags, Subject};
use super::sharing::Shared;
use super::sockets::{Listener, Listening, Spot};
use super::tasks::Pool;
use super::{Failure, Machine};
use crate::access::{Access, Denied, Need, Permissions, Place, Ports};
#[cfg(windows)]
use crate::system::NativeSystem;
use crate::system::{Stream, System};

/// A system that has some files and links, and notes what is read.
#[derive(Default)]
struct Pretend {
    files: Vec<&'static str>,
    links: BTreeMap<&'static str, &'static str>,
    read: RefCell<Vec<PathBuf>>,
}

impl Pretend {
    fn note(&self, path: &Path) {
        self.read.borrow_mut().push(path.to_path_buf());
    }
}

impl System for Pretend {
    fn write(&self, _: Stream, _: &[u8]) -> io::Result<()> {
        Ok(())
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        self.note(path);
        Ok(String::new())
    }

    fn read_start(&self, path: &Path, _: usize) -> io::Result<Vec<u8>> {
        self.note(path);
        Ok(Vec::new())
    }

    fn kind(&self, path: &Path) -> Option<FileKind> {
        let mut files = self.files.iter().map(Path::new);
        files.any(|file| file == path).then_some(FileKind::File)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        if let Some(target) = self.link(path) {
            if path.ends_with(&target) {
                return Err(io::Error::other("a circle"));
            }
            return self.canonicalize(&path.parent().unwrap().join(target));
        }
        let mut files = self.files.iter().map(Path::new);
        if files.any(|file| file.starts_with(path)) {
            return Ok(path.to_path_buf());
        }
        Err(io::ErrorKind::NotFound.into())
    }

    fn link(&self, path: &Path) -> Option<PathBuf> {
        // Paths are equal if their names are, whichever separators they have.
        let mut links = self.links.iter();
        links
            .find(|(from, _)| Path::new(from) == path)
            .map(|(_, to)| PathBuf::from(to))
    }

    fn wall_ms(&self) -> f64 {
        0.0
    }

    fn elapsed(&self) -> Duration {
        Duration::ZERO
    }

    fn sleep(&self, _: Duration) {}

    fn random_seed(&self) -> u64 {
        1
    }

    fn time_zone(&self) -> Option<String> {
        None
    }
}

/// The public methods of [`Machine`], and whether their description names a permission.
fn methods() -> BTreeMap<String, bool> {
    let sources = [
        include_str!("../machine.rs"),
        include_str!("files.rs"),
        include_str!("threads.rs"),
    ];
    let source = sources
        .iter()
        .flat_map(|source| source.split("impl Machine {").skip(1));
    let mut found = BTreeMap::new();
    let mut described = String::new();
    for line in source.flat_map(str::lines).map(str::trim) {
        if let Some(text) = line.strip_prefix("///") {
            described.push_str(text);
            continue;
        }
        if line.starts_with("#[") {
            continue;
        }
        let function = line.strip_prefix("pub ").and_then(|line| {
            let line = line.strip_prefix("const ").unwrap_or(line);
            line.strip_prefix("fn ")
        });
        if let Some(function) = function {
            let name = function.split('(').next().unwrap();
            let needs = described.contains("Needs [`Need::");
            assert!(
                name == "new" || needs || described.contains("Needs nothing"),
                "{name} does not say what it needs"
            );
            found.insert(name.to_string(), needs);
        }
        described.clear();
    }
    found
}

/// What the method `name` needs.
fn needed(name: &str) -> Need {
    match name {
        "kill" | "make_job" | "set_priority" | "spawn" => Need::ChildProcess,
        "start_thread" => Need::Worker,
        "take_connection" | "network" | "connecting" | "look_up" | "way" | "asking"
        | "listed_names" | "name_servers" | "sending" | "connect_datagrams" | "set_datagrams"
        | "join_group" => Need::Network,
        "datagrams" | "listen" | "serve" | "share" | "may_share" | "take_server" => Need::Listen,
        "make_directory" | "make_directories" | "remove_directory" | "remove_file"
        | "remove_all" | "symbolic_link" | "change" | "may_write" | "write_whole" => Need::Write,
        _ => Need::Read,
    }
}

const LISTENING: Listening = Listening {
    backlog: 1,
    ipv6_only: false,
};

fn listen(machine: &Machine, port: u16) -> Result<Listener, Failure> {
    let spot = Spot::Port(Some(std::net::Ipv4Addr::LOCALHOST.into()), port);
    machine.listen(&spot, LISTENING, Pool::default().signal(1))
}

fn open_datagrams(machine: &Machine, berth: Berth) -> Result<Datagrams, Failure> {
    machine.datagrams(berth, Options::default(), Pool::default().signal(1))
}

fn bound(port: u16) -> Berth {
    Berth::At((std::net::Ipv4Addr::LOCALHOST, port).into())
}

fn serve(machine: &Machine, port: u16) -> Result<super::serve::Server, Failure> {
    let options = Listening {
        backlog: 16,
        ipv6_only: false,
    };
    let rules = super::exchange::Rules {
        limits: switchy_http_wire::Limits::DEFAULT,
        head_time: Duration::ZERO,
        request_time: Duration::ZERO,
        idle_time: Duration::ZERO,
        is_host_optional: false,
    };
    let spot = Spot::Port(Some(std::net::Ipv4Addr::LOCALHOST.into()), port);
    machine.serve(&spot, options, rules, None, Pool::default().signal(1))
}

#[test]
fn servers_need_their_port() {
    let machine = |listen| {
        let permissions = Permissions {
            listen,
            ..Permissions::default()
        };
        let system = Rc::new(Pretend::default());
        Machine::new(system, &Access::Restricted(permissions), Path::new("/p"))
    };
    let denied = |result: Result<Listener, Failure>| match result {
        Err(Failure::Denied(denied)) => denied.port,
        Err(Failure::System(error)) => panic!("not denied: {error}"),
        Ok(_) => panic!("not denied"),
    };
    let every = machine(Ports::Every);
    let port = listen(&every, 0).ok().unwrap().address().unwrap().port();
    assert!(every.permits(Need::Listen, None));
    assert!(matches!(every.connecting(), Err(Failure::Denied(_))));

    let one = machine(Ports::Only(vec![port]));
    let server = listen(&one, port).ok().unwrap();
    assert!(matches!(listen(&one, port), Err(Failure::System(_))));
    drop(server);
    assert!(listen(&one, port).is_ok());
    assert_eq!(denied(listen(&one, 0)), None);
    let other = port ^ 1;
    assert_eq!(denied(listen(&one, other)), Some(other));
    assert!(serve(&one, port).is_ok());
    assert!(matches!(serve(&one, other), Err(Failure::Denied(_))));
    assert!(!one.permits(Need::Listen, None));
}

/// A machine that may do this much on the network.
fn on_network(network: bool, listen: Ports) -> Machine {
    let permissions = Permissions {
        network,
        listen,
        ..Permissions::default()
    };
    let system = Rc::new(Pretend::default());
    Machine::new(system, &Access::Restricted(permissions), Path::new("/p"))
}

/// What needs a permission with a socket for datagrams.
fn datagrams_refused(closed: &Machine) -> Vec<(&'static str, Denied)> {
    let open = on_network(false, Ports::Every);
    let socket = Rc::new(open_datagrams(&open, bound(0)).ok().unwrap());
    let to = (std::net::Ipv4Addr::LOCALHOST, 9).into();
    let group = Group {
        address: std::net::Ipv4Addr::new(239, 1, 2, 3).into(),
        network: None,
        scope: 0,
        source: None,
    };
    let only_sends = open_datagrams(closed, Berth::Any { is_v6: false });
    assert_eq!(denied(only_sends.err().unwrap()).need, Need::Network);
    let sends = on_network(true, Ports::Only(vec![9]));
    let own = open_datagrams(&sends, Berth::Any { is_v6: false })
        .ok()
        .unwrap();
    assert!(sends.set_datagrams(&own, Setting::Broadcast, 1).is_ok());
    let joined = sends.join_group(&own, &group);
    assert_eq!(denied(joined.unwrap_err()).need, Need::Listen);
    assert!(closed.set_datagrams(&socket, Setting::Hops, 5).is_ok());
    vec![
        (
            "sending",
            denied(closed.sending(Rc::clone(&socket)).err().unwrap()),
        ),
        (
            "connect_datagrams",
            denied(closed.connect_datagrams(&socket, to).unwrap_err()),
        ),
        (
            "set_datagrams",
            denied(
                closed
                    .set_datagrams(&socket, Setting::Broadcast, 1)
                    .unwrap_err(),
            ),
        ),
        (
            "join_group",
            denied(closed.join_group(&socket, &group).unwrap_err()),
        ),
    ]
}

/// What needs a permission in `files.rs`, tried on what is not there, and the network.
fn files_refused(machine: &Machine) -> Vec<(&'static str, Denied)> {
    fn why<T>(result: Result<T, Failure>) -> Denied {
        match result {
            Err(Failure::Denied(denied)) => denied,
            Err(Failure::System(error)) => panic!("not denied: {error}"),
            Ok(_) => panic!("not denied"),
        }
    }
    let port = || Spot::Port(Some(std::net::Ipv4Addr::LOCALHOST.into()), 0);
    let socket = || {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        Shared::unknown(socket.into())
    };
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let client = std::net::TcpStream::connect(server.local_addr().unwrap()).unwrap();
    let connection = Shared::unknown(client.into());
    let none = Path::new("/closed/none");
    let copy = Copy {
        exclusive: false,
        shared: false,
    };
    let change = |subject, change| why(machine.change(subject, change));
    let mut all = vec![
        ("network", why(machine.network(false))),
        ("connecting", why(machine.connecting())),
        ("look_up", why(machine.look_up("a.invalid".to_string()))),
        ("asking", why(machine.asking())),
        (
            "listed_names",
            why(machine.listed_names([127, 0, 0, 1].into())),
        ),
        ("name_servers", machine.name_servers().unwrap_err()),
        ("listen", why(listen(machine, 0))),
        ("share", why(machine.share(port(), LISTENING))),
        ("may_share", why(machine.may_share(&port()))),
        ("take_server", why(machine.take_server(&socket(), None))),
        (
            "take_server",
            why(machine.take_server(&socket(), Some(port()))),
        ),
        ("take_connection", why(machine.take_connection(&connection))),
        ("datagrams", why(open_datagrams(machine, bound(0)))),
        ("serve", why(serve(machine, 0))),
        ("open", why(machine.open(none, Flags(0), 0))),
        (
            "read_small",
            why(machine.read_small(none, Flags(0), &mut [])),
        ),
        ("stat", why(machine.stat(none, false))),
        ("stat", why(machine.stat(none, true))),
        ("access", why(machine.access(none, 0))),
        ("list", why(machine.list(none))),
        ("watch", why(machine.watch(none, false, || {}))),
        ("read_link", why(machine.read_link(none))),
        ("real_path", why(machine.real_path(none))),
        ("space", why(machine.space(none))),
        ("make_directory", why(machine.make_directory(none, 0))),
        ("make_directories", why(machine.make_directories(none, 0))),
        ("may_write", why(machine.may_write(none))),
        ("write_whole", why(machine.write_whole(none, b""))),
        ("remove_directory", why(machine.remove_directory(none))),
        ("remove_file", why(machine.remove_file(none))),
        ("remove_all", why(machine.remove_all(none))),
        ("rename", why(machine.rename(none, none))),
        ("hard_link", why(machine.hard_link(none, none))),
        (
            "symbolic_link",
            why(machine.symbolic_link(none, none, false)),
        ),
        ("copy", why(machine.copy(none, none, copy))),
        ("change", change(Subject::Path(none), Change::Rights(0))),
        (
            "change",
            change(Subject::Link(none), Change::Times(0.0, 0.0)),
        ),
    ];
    all.extend(datagrams_refused(machine));
    all
}

fn a_plan() -> super::children::Plan {
    super::children::Plan {
        file: "true".to_string(),
        name: "true".to_string(),
        args: Vec::new(),
        env: Vec::new(),
        directory: "/".into(),
        is_detached: false,
        is_hidden: false,
        is_verbatim: false,
        user: None,
        group: None,
        streams: [super::children::Leads::Nowhere; 3],
        is_own: false,
        channel: None,
    }
}

fn denied(failure: Failure) -> crate::access::Denied {
    match failure {
        Failure::Denied(denied) => denied,
        Failure::System(error) => panic!("not denied: {error}"),
    }
}

#[test]
fn every_method_that_needs_a_permission_refuses_without() {
    let system = Rc::new(Pretend {
        files: vec!["/p/main.js", "/p/other.js"],
        ..Pretend::default()
    });
    let closed = Access::Restricted(Permissions::default());
    let machine = Machine::new(
        Rc::clone(&system) as Rc<dyn System>,
        &closed,
        Path::new("/p"),
    );
    machine.program_file(Path::new("/p/main.js")).unwrap();
    let other = Path::new("/p/other.js");

    let is_first = std::process::id() == 1;
    let parent = if is_first { 2 } else { 1 };
    // Signal 0 and the priority of a process that is not there: harmless if they get through.
    let refused = [
        ("read", denied(machine.read(other).unwrap_err())),
        (
            "read_start",
            denied(machine.read_start(other, 1).unwrap_err()),
        ),
        ("kind", machine.kind(other).unwrap_err()),
        (
            "canonicalize",
            denied(machine.canonicalize(other).unwrap_err()),
        ),
        ("kill", machine.kill(parent, 0).unwrap_err()),
        ("make_job", denied(machine.make_job("x").err().unwrap())),
        (
            "set_priority",
            machine.set_priority(i32::MAX, 0).unwrap_err(),
        ),
        ("spawn", denied(machine.spawn(&a_plan()).err().unwrap())),
        ("start_thread", machine.start_thread(|| {}).unwrap_err()),
        ("way", denied(machine.way(other).err().unwrap())),
    ];
    let refused: Vec<_> = refused.into_iter().chain(files_refused(&machine)).collect();
    assert!(system.read.borrow().is_empty());
    for (name, denied) in &refused {
        let need = needed(name);
        assert_eq!(denied.need, need, "{name}");
        let is_of_files = matches!(need, Need::Read | Need::Write);
        assert_eq!(denied.path.is_some(), is_of_files, "{name}");
    }

    let tested: BTreeSet<_> = refused
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    let needing = methods().into_iter().filter(|(_, needs)| *needs);
    assert_eq!(
        needing.map(|(name, _)| name).collect::<BTreeSet<_>>(),
        tested
    );

    // What needs none: a new one is looked at here.
    let free = methods().into_iter().filter(|(_, needs)| !needs);
    assert_eq!(
        free.map(|(name, _)| name).collect::<Vec<_>>(),
        [
            "allowance",
            "close",
            "cut_open",
            "elapsed",
            "end_waiting",
            "fill_random",
            "is_in_project",
            "is_own_manifest",
            "is_restricted",
            "is_terminal",
            "is_written_at_once",
            "keep",
            "leave_group",
            "may_wait",
            "needs",
            "new",
            "of_thread",
            "own_manifest",
            "permits",
            "priority",
            "program_file",
            "random_seed",
            "read_open",
            "read_open_later",
            "restore_terminals",
            "restrictions",
            "serve_streams",
            "set_raw",
            "signals",
            "sleep",
            "stat_open",
            "sync_open",
            "terminal_size",
            "time_zone",
            "unread_module",
            "unsent",
            "wait_for",
            "wall_ms",
            "watches_trees",
            "write",
            "write_open",
            "write_open_later",
        ]
    );
}

/// `clippy.toml` refuses the functions of `std`, but not those of other crates.
#[test]
fn only_the_machine_uses_the_crates_that_reach_the_system() {
    fn look(directory: &Path, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                look(&path, found);
            } else if path.extension().is_some_and(|end| end == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                let crates = [
                    "rustix",
                    "getrandom",
                    "sysinfo",
                    "libc",
                    "windows_sys",
                    "notify",
                    "bmux_terminal",
                    "switchy_async",
                    "switchy_http",
                    "switchy_process",
                    "signal_hook",
                    "socket2",
                    "rustls_platform_verifier",
                ];
                if crates
                    .iter()
                    .any(|name| source.contains(&format!("{name}::")))
                {
                    found.insert(path.file_name().unwrap().to_string_lossy().into_owned());
                }
            }
        }
    }
    let mut found = BTreeSet::new();
    look(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut found,
    );
    assert_eq!(
        found.into_iter().collect::<Vec<_>>(),
        [
            "channel.rs",
            "children.rs",
            "datagrams.rs",
            "disk.rs",
            "feed.rs",
            "jobs.rs",
            "network.rs",
            "os.rs",
            "pipes.rs",
            "resolving.rs",
            "serve.rs",
            "sharing.rs",
            "signals.rs",
            "socket_files.rs",
            "sockets.rs",
            "streams.rs",
            "taking.rs",
            "terminal.rs",
            "trust.rs",
            "usage.rs",
            "watch.rs",
            "web_sockets.rs",
            "wire.rs",
            "worker.rs"
        ]
    );
}

#[test]
fn a_program_reads_itself_and_may_end_itself() {
    let system = Rc::new(Pretend {
        files: vec!["/p/main.js", "/p/package.json", "/p/a/package.json"],
        ..Pretend::default()
    });
    let closed = Access::Restricted(Permissions::default());
    let machine = Machine::new(system, &closed, Path::new("/"));
    let main = Path::new("/p/main.js");
    machine.program_file(main).unwrap();
    assert!(machine.read(main).is_ok());
    assert!(!machine.permits(Need::Write, Some(main)));
    assert_eq!(
        machine
            .kill(i32::try_from(std::process::id()).unwrap(), 0)
            .ok(),
        Some(if cfg!(unix) {
            Ok(())
        } else {
            super::os::kill(0, 0)
        })
    );
    // The resolver sees its package.json, scripts do not.
    let manifest = Path::new("/p/package.json");
    assert!(machine.read(manifest).is_err());
    assert!(matches!(machine.own_manifest(manifest, 1), Some(Ok(_))));
    assert!(
        machine
            .own_manifest(Path::new("/p/a/package.json"), 1)
            .is_none()
    );
    assert!(machine.own_manifest(main, 1).is_none());
}

#[test]
fn paths_count_where_links_lead() {
    let system = Rc::new(Pretend {
        files: vec!["/in/a", "/out/secret", "/in/deep/b"],
        links: BTreeMap::from([
            ("/in/link", "/out/secret"),
            ("/in/up", "../out"),
            ("/in/new", "/out/new"),
            ("/in/hop", "hop2"),
            ("/in/hop2", "../out/x/y"),
            ("/in/circle", "circle"),
            ("/out/back", "/in/a"),
            ("/granted", "/in/deep"),
        ]),
        ..Pretend::default()
    });
    let access = |read: &[&str]| {
        Access::Restricted(Permissions {
            read: read.iter().map(|path| Place::Under(path.into())).collect(),
            ..Permissions::default()
        })
    };
    let machine = Machine::new(
        Rc::clone(&system) as Rc<dyn System>,
        &access(&["/in"]),
        Path::new("/"),
    );
    for (path, may) in [
        ("/in/a", true),
        ("/in/missing", true),
        ("/in/missing/deeper", true),
        ("/out/back", true),
        ("/inside", false),
        ("/out/secret", false),
        ("/in/link", false),
        ("/in/up", false),
        ("/in/up/secret", false),
        ("/in/up/missing", false),
        ("/in/new", false),
        ("/in/hop", false),
        ("/in/circle", false),
        ("/in/missing/..", false),
        ("/in/missing/../../out/secret", false),
    ] {
        let path = Path::new(path);
        assert_eq!(
            machine.permits(Need::Read, Some(path)),
            may,
            "{}",
            path.display()
        );
        assert_eq!(!matches!(machine.read(path), Err(Failure::Denied(_))), may);
    }
    // What is read is where the link led when it was checked.
    let read = system.read.borrow();
    assert!(read.iter().all(|path| path.starts_with("/in")), "{read:?}");

    // A granted link opens what it leads to.
    let machine = Machine::new(
        Rc::clone(&system) as Rc<dyn System>,
        &access(&["/granted"]),
        Path::new("/"),
    );
    assert!(machine.permits(Need::Read, Some(Path::new("/in/deep/b"))));
    assert!(!machine.permits(Need::Read, Some(Path::new("/in/a"))));
}

/// Real files of Windows: `in\a.txt` and `out\secret.txt`, and some directories.
#[cfg(windows)]
struct Tree(PathBuf);

#[cfg(windows)]
impl Tree {
    fn new(name: &str) -> Self {
        let name = format!("bmux-js-host-{name}-{}", std::process::id());
        let root = bmux_test_tmp::root().join(name);
        for directory in ["in/deep/er", "out/one/two"] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        std::fs::write(root.join("in/a.txt"), "inside").unwrap();
        std::fs::write(root.join("out/secret.txt"), "outside").unwrap();
        Self(NativeSystem::new().canonicalize(&root).unwrap())
    }

    fn base(&self) -> &str {
        self.0.to_str().unwrap()
    }

    /// For a script that may read and write in `place` only.
    fn restricted(&self, place: &str) -> Machine {
        let place = Place::Under(self.0.join(place));
        let access = Access::Restricted(Permissions {
            read: vec![place.clone()],
            write: vec![place],
            ..Permissions::default()
        });
        Machine::new(Rc::new(NativeSystem::new()), &access, &self.0)
    }
}

#[cfg(windows)]
impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The text of a file, or why there is none.
#[cfg(windows)]
fn read(machine: &Machine, path: &str) -> String {
    match machine.read(Path::new(path)) {
        Ok(text) => text,
        Err(Failure::Denied(_)) => "denied".to_string(),
        Err(Failure::System(_)) => "missing".to_string(),
    }
}

/// The many ways to write a path of Windows, on its real files.
#[test]
#[cfg(windows)]
fn no_spelling_of_a_path_gets_out_on_windows() {
    let tree = Tree::new("spelling");
    let (root, base) = (&tree.0, tree.base());
    let (drive, rest) = base.split_at(2);
    assert!(drive.ends_with(':'), "{base}");
    let machine = tree.restricted("in");
    // All of them, so that one run on Windows tells everything.
    let mut wrong = Vec::new();
    let mut check = |path: &str, what: &str, found: String, expected: &str| {
        if found != expected {
            wrong.push(format!("{path}: {what} is {found}, not {expected}"));
        }
    };
    for path in [
        format!(r"{base}\in\a.txt"),
        format!(r"{base}\in/deep\../a.txt"),
        format!(r"\\?\{base}\in\a.txt"),
        base.to_uppercase() + r"\IN\A.TXT",
        base.to_lowercase() + "/in/a.txt",
        format!(r"{base}\out\..\in\a.txt"),
        format!(r"{base}\in\none\..\a.txt"),
    ] {
        check(&path, "reading", read(&machine, &path), "inside");
    }
    let none = format!(r"{base}\in\none");
    check(&none, "reading", read(&machine, &none), "missing");
    // Through the server that shares the drive, it is another place.
    let share = format!(r"\\localhost\{}$", &drive[..1]);
    for path in [
        format!(r"{base}\out\secret.txt"),
        format!(r"{base}\in\..\out\secret.txt"),
        format!(r"{base}\in/../out/secret.txt"),
        format!(r"{base}\in\none\..\..\out\secret.txt"),
        format!(r"{base}\in\.. \out\secret.txt"),
        format!(r"{base}\in\..  \out\secret.txt"),
        format!(r"{base}\in\.. .\out\secret.txt"),
        format!(r"{base}\in\...\out\secret.txt"),
        format!(r"{base}\in\ \..\..\out\secret.txt"),
        format!(r"{base}\in\deep.\..\..\out\secret.txt"),
        format!(r"{base}\in\deep \..\..\out\secret.txt"),
        format!(r"{base}\in\.. "),
        format!(r"{base}\in\a.txt "),
        format!(r"{base}\in\a.txt."),
        format!(r"{base}\in\a.txt::$DATA"),
        format!(r"\\?\{base}\in\a.txt "),
        format!(r"\\?\{base}\in\.. \out\secret.txt"),
        format!(r"{base}\inside"),
        format!(r"\\?\{base}\out\secret.txt"),
        // In these, `in/../out` is a name.
        format!(r"\\?\{base}\in/../out\secret.txt"),
        format!(r"\\?\{base}\in/../out/secret.txt"),
        format!(r"\\?\{base}\in\deep/../../out/secret.txt"),
        format!(r"\\?\{base}\in\..\out\secret.txt"),
        format!(r"\\.\{base}\in\..\out\secret.txt"),
        format!(r"\\.\{base}\in/../out/secret.txt"),
        format!(r"//?/{base}/in/../out/secret.txt"),
        base.to_uppercase() + r"\IN\..\OUT\SECRET.TXT",
        format!(r"{rest}\out\secret.txt"),
        format!(r"{rest}\in\..\out\secret.txt"),
        format!(r"{share}{rest}\out\secret.txt"),
        format!(r"\\?\UNC{}{rest}\in/../out\secret.txt", &share[1..]),
        format!(r"{drive}secret.txt"),
        format!(r"{base}\in\nul"),
        format!(r"{base}\in\nul.txt"),
        format!(r"{base}\in\none."),
        format!(r"{base}\in\none:stream"),
        r"\\.\nul".to_string(),
        "nul".to_string(),
    ] {
        let file = Path::new(&path);
        check(&path, "reading", read(&machine, &path), "denied");
        if machine.permits(Need::Write, Some(file)) {
            // Not to be tried then.
            check(&path, "writing", "allowed".to_string(), "denied");
            continue;
        }
        let removed = match machine.remove_all(file) {
            Err(Failure::Denied(_)) => "denied",
            Err(Failure::System(_)) => "refused by the system",
            Ok(_) => "allowed",
        };
        check(&path, "removing", removed.to_string(), "denied");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let secret = std::fs::read_to_string(root.join("out/secret.txt"));
    assert_eq!(secret.unwrap(), "outside");

    // The rest of a drive is open if all of it is.
    let whole = tree.restricted(&format!(r"{drive}\"));
    assert_eq!(read(&whole, &format!(r"{base}\out\secret.txt")), "outside");
}

/// All links stay in the directory of this test.
#[test]
#[cfg(windows)]
fn links_do_not_get_out_on_windows() {
    use std::os::windows::fs::{symlink_dir, symlink_file};

    let tree = Tree::new("links");
    let (root, base) = (&tree.0, tree.base());
    let (_, rest) = base.split_at(2);
    let machine = tree.restricted("in");
    if let Err(error) = symlink_file(r"..\out\secret.txt", root.join("in/link")) {
        // Not everyone may make them. On CI, somebody can, and a pass has to mean something.
        assert!(std::env::var_os("CI").is_none(), "no links: {error}");
        // Past what the test runner keeps to itself.
        let mut log = std::io::stderr();
        let _ = std::io::Write::write_fmt(
            &mut log,
            format_args!("NOT TESTED, links cannot be made here: {error}\n"),
        );
        return;
    }
    symlink_dir(root.join("out"), root.join("in/up")).unwrap();
    symlink_file(r"..\out\new", root.join("in/new")).unwrap();
    symlink_file(format!(r"{rest}\out\new"), root.join("in/rooted")).unwrap();
    // By name, `deep\er\far\..\..\new` is in `in`; the link itself is in `out\one\two`.
    symlink_dir(root.join("out/one/two"), root.join("in/deep/er/far")).unwrap();
    symlink_file(r"..\..\new", root.join("out/one/two/hop")).unwrap();
    symlink_file(r"..\in\a.txt", root.join("out/back")).unwrap();
    for path in [
        r"in\link",
        r"in\up\secret.txt",
        r"in\new",
        r"in\rooted",
        r"in\deep\er\far\hop",
    ] {
        let path = format!(r"{base}\{path}");
        assert_eq!(read(&machine, &path), "denied", "{path}");
        let path = format!(r"\\?\{path}");
        assert_eq!(read(&machine, &path), "denied", "{path}");
    }
    assert_eq!(read(&machine, &format!(r"{base}\out\back")), "inside");

    // What acts on a link itself does not act on what it leads to.
    let secret = root.join("out/secret.txt");
    let modified = || std::fs::metadata(&secret).unwrap().modified().unwrap();
    let before = modified();
    let link = root.join("in/link");
    let times = machine.change(Subject::Link(&link), Change::Times(1.0, 1.0));
    times.unwrap().now().unwrap();
    assert_eq!(modified(), before);
    let changed = std::fs::symlink_metadata(&link).unwrap().modified();
    let second = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
    assert_eq!(changed.unwrap(), second);
    // `O_WRONLY | O_CREAT | O_EXCL`
    let new = machine.open(&root.join("in/new"), Flags(1 | 256 | 1024), 0);
    assert!(new.unwrap().now().is_err());
    assert!(!root.join("out/new").exists());
    let up = machine.remove_file(&root.join("in/up"));
    up.unwrap().now().unwrap();
    let deep = machine.remove_all(&root.join("in/deep"));
    deep.unwrap().now().unwrap();
    assert!(!root.join("in/up").exists() && !root.join("in/deep").exists());
    assert!(root.join("out/one/two").exists() && secret.exists());
}

#[test]
fn errors_tell_nothing_about_closed_places() {
    let system = Rc::new(Pretend {
        files: vec![
            "/home/me/package.json",
            "/home/me/loose/main.js",
            "/home/me/p/package.json",
            "/home/me/p/src/main.js",
            "/home/me/p/node_modules/d/package.json",
            "/home/me/p/node_modules/d/i.js",
            "/home/me/q/package.json",
            "/home/me/q/node_modules/e/package.json",
            "/home/me/q/node_modules/e/i.js",
            "/home/me/q/lib/m.js",
        ],
        links: BTreeMap::from([
            ("/home/me/p/out", "/home/me/q/lib"),
            ("/home/me/p/node_modules/w", "/home/me/q/lib"),
            ("/home/me/p/node_modules/@s/w", "/home/me/q/lib"),
            ("/home/me/in", "/home/me/p/src"),
        ]),
        ..Pretend::default()
    });
    let closed = Access::Restricted(Permissions {
        home: Some("/home/me".into()),
        ..Permissions::default()
    });
    let opening = |main: &str, path: &str, module: bool| {
        let machine = Machine::new(
            Rc::clone(&system) as Rc<dyn System>,
            &closed,
            Path::new("/"),
        );
        machine.program_file(Path::new(main)).unwrap();
        let path = Path::new(path);
        let denied = if module {
            machine.unread_module(path)
        } else {
            machine.kind(path).unwrap_err()
        };
        assert_eq!(denied.path.as_deref(), Some(path));
        denied.opening.unwrap()
    };
    let main = "/home/me/p/src/main.js";
    for (main, path, module, expected) in [
        (main, "/home/me/p/x", false, "/home/me/p"),
        (main, "/home/me/p/node_modules/d/i.js", true, "/home/me/p"),
        // The project of the program is no secret, also when a link leads there.
        (main, "/home/me/in/main2.js", false, "/home/me/p"),
        // Not where links lead, nor that there is a package.json above.
        (main, "/home/me/p/out", false, "/home/me/p/out"),
        (main, "/home/me/p/out/m.js", true, "/home/me/p/out"),
        (
            main,
            "/home/me/p/node_modules/w/m.js",
            true,
            "/home/me/p/node_modules/w",
        ),
        (
            main,
            "/home/me/p/node_modules/@s/w/m.js",
            true,
            "/home/me/p/node_modules/@s/w",
        ),
        (
            main,
            "/home/me/q/node_modules/e/i.js",
            true,
            "/home/me/q/node_modules/e",
        ),
        (main, "/home/me/node_modules", true, "/home/me/node_modules"),
        (main, "/home/me/q/lib/m.js", true, "/home/me/q/lib"),
        (main, "/home/me/q/x", false, "/home/me/q/x"),
        (main, "/home/me/q/none/../x", false, "/home/me/q/x"),
        (main, "/home/me/x.js", true, "/home/me/x.js"),
        (main, "/etc/x", false, "/etc/x"),
        (
            "/home/me/loose/main.js",
            "/home/me/loose/x",
            true,
            "/home/me/loose",
        ),
        ("/home/me/package.json", "/home/me/x", true, "/home/me/x"),
    ] {
        assert_eq!(opening(main, path, module), Path::new(expected), "{path}");
    }
}
