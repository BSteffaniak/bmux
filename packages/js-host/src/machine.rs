//! The only way from scripts to the operating system.
//!
//! [`Machine`] holds the [`System`], and nothing else in this crate does (`clippy.toml` refuses
//! the functions of `std` that would go around it). Every method either needs a permission, which
//! it checks, or says why it needs none.

pub mod channel;
pub mod children;
pub mod datagrams;
mod disk;
pub mod exchange;
mod feed;
pub mod files;
pub mod jobs;
pub mod names;
pub mod network;
pub mod os;
#[cfg(windows)]
mod pipes;
pub mod replies;
pub mod resolving;
pub mod serve;
pub mod sharing;
pub mod signals;
#[cfg(unix)]
mod socket_files;
pub mod sockets;
pub mod streams;
#[cfg(windows)]
mod taking;
pub mod tasks;
mod terminal;
pub mod threads;
pub mod tls;
pub mod trust;
mod usage;
pub mod watch;
pub mod web_sockets;
mod wire;
mod worker;

use std::cell::OnceCell;
use std::ffi::OsStr;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use bmux_js_resolve::FileKind;

use children::{Plan, Started};
use datagrams::{Berth, Datagrams, Group, Options, Sending, Setting};
use exchange::Rules;
use files::OpenFiles;
use jobs::Job;
use network::{Network, Times};
use resolving::{Asking, Settings};
use serve::{Secure, Server};
use sharing::Shared;
use signals::Signals;
use sockets::{Found, Listener, Listening, Modes, Sockets, Spot};
use streams::{Door, Way};
use tasks::{Signal, Task};
use watch::Watcher;
use worker::Worker;

use crate::access::{Access, Denied, Need, Permissions, Place};
use crate::system::{Stream, System, is_plain_name, real_path};

// Facts that every script may know.
pub use os::{addresses, cpus, groups, id, load, memory, names, resident, umask, uptime, user};
pub use usage::{libc_version, shared_objects, thread_times, usage};

/// Links followed to find out where a path leads, as many as Linux follows.
const MAX_LINKS: usize = 40;
/// Bytes of a path; no system takes longer ones.
const MAX_PATH: usize = 1 << 16;

const MANIFEST: &str = "package.json";
const NODE_MODULES: &str = "node_modules";

/// Why something was not done.
#[derive(Debug)]
pub enum Failure {
    Denied(Denied),
    System(io::Error),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::System(error)
    }
}

impl From<Denied> for Failure {
    fn from(denied: Denied) -> Self {
        Self::Denied(denied)
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(denied) => denied.fmt(f),
            Self::System(error) => error.fmt(f),
        }
    }
}

/// The program that runs.
#[derive(Clone)]
struct Program {
    /// Its file, without links, if it is in one: it may always read that.
    file: Option<PathBuf>,
    /// The directory of the project it belongs to.
    project: Option<PathBuf>,
}

/// What another thread of the program may do: as much as the one that starts it.
pub struct Allowance {
    permissions: Option<Permissions>,
    links: [Vec<PathBuf>; 2],
    program: Option<Program>,
}

/// The operating system, as far as a script may use it.
pub struct Machine {
    system: Rc<dyn System>,
    /// `None` when it may do everything.
    permissions: Option<Permissions>,
    /// The places in the permissions that are links: to read, and to write.
    links: [Vec<PathBuf>; 2],
    open: OpenFiles,
    watcher: Watcher,
    signals: Signals,
    /// Once something was asked for.
    network: OnceCell<Rc<Network>>,
    sockets: OnceCell<Sockets>,
    worker: OnceCell<Rc<Worker>>,
    /// Where a program that is in no file runs.
    directory: PathBuf,
    program: OnceCell<Program>,
    /// A script started it: its file is not one that the person named.
    is_thread: bool,
}

impl Machine {
    /// A machine open as `access` says, for a program that runs in `directory`. The places in
    /// `access` are looked up now: a link that changes later does not move them.
    pub fn new(system: Rc<dyn System>, access: &Access, directory: &Path) -> Self {
        // Who opens a link opens it as well as what it leads to.
        let entries = |places: &[Place]| {
            let entry = |place: &Place| match place {
                Place::Everywhere => None,
                Place::Under(path) => entry(&*system, path).filter(|p| system.link(p).is_some()),
            };
            places.iter().filter_map(entry).collect()
        };
        let links = match access {
            Access::Open => [Vec::new(), Vec::new()],
            Access::Restricted(p) => [entries(&p.read), entries(&p.write)],
        };
        let permissions = match access {
            Access::Open => None,
            Access::Restricted(permissions) => {
                let real = |places: &[Place]| {
                    let real = |place: &Place| match place {
                        Place::Everywhere => Place::Everywhere,
                        Place::Under(path) => {
                            Place::Under(leads_to(&*system, path).unwrap_or_else(|| path.clone()))
                        }
                    };
                    places.iter().map(real).collect()
                };
                Some(Permissions {
                    read: real(&permissions.read),
                    write: real(&permissions.write),
                    home: permissions
                        .home
                        .as_ref()
                        .map(|home| leads_to(&*system, home).unwrap_or_else(|| home.clone())),
                    ..permissions.clone()
                })
            }
        };
        let open = OpenFiles::default();
        Self {
            system,
            permissions,
            links,
            signals: Signals::new(open.terminals()),
            open,
            watcher: Watcher::default(),
            network: OnceCell::new(),
            sockets: OnceCell::new(),
            worker: OnceCell::new(),
            directory: directory.to_path_buf(),
            program: OnceCell::new(),
            is_thread: false,
        }
    }

    // ---------- What needs no permission ----------

    /// The same for another thread of a program. Needs nothing.
    pub fn of_thread(system: Rc<dyn System>, may: Allowance, directory: &Path) -> Self {
        let machine = Self::new(system, &Access::Open, directory);
        Self {
            permissions: may.permissions,
            links: may.links,
            program: may.program.map_or_else(OnceCell::new, OnceCell::from),
            is_thread: true,
            ..machine
        }
    }

    /// What the script may do, for a thread that it starts: links are not looked up again, so
    /// what the script changed since opens nothing. Needs nothing.
    pub fn allowance(&self) -> Allowance {
        Allowance {
            permissions: self.permissions.clone(),
            links: self.links.clone(),
            program: self.is_restricted().then(|| self.program().clone()),
        }
    }

    /// Writes to the program's own output. Needs nothing: that is what the person sees.
    pub fn write(&self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        self.system.write(stream, bytes)
    }

    /// `Date.now()`. Needs nothing.
    pub fn wall_ms(&self) -> f64 {
        self.system.wall_ms()
    }

    /// Time since the start. Needs nothing.
    pub fn elapsed(&self) -> Duration {
        self.system.elapsed()
    }

    /// The signals that the script listens for. Needs nothing: they come to this process.
    pub const fn signals(&self) -> &Signals {
        &self.signals
    }

    /// Waits. Needs nothing.
    pub fn sleep(&self, duration: Duration) {
        self.system.sleep(duration);
    }

    /// Fills `bytes` with random ones of the system, fit for keys. Needs nothing.
    pub fn fill_random(&self, bytes: &mut [u8]) -> io::Result<()> {
        self.system.fill_random(bytes)
    }

    /// Where `Math.random()` starts. Needs nothing.
    pub fn random_seed(&self) -> u64 {
        self.system.random_seed()
    }

    /// The local time zone. Needs nothing.
    pub fn time_zone(&self) -> Option<String> {
        self.system.time_zone()
    }

    /// The priority of a process (0: this one). Needs nothing: it is no secret.
    #[allow(clippy::unused_self)] // Only through this can it be set.
    #[cfg_attr(not(unix), allow(clippy::missing_const_for_fn))]
    pub fn priority(&self, pid: i32) -> Result<i32, i32> {
        os::priority(pid, None)
    }

    /// The real path of the program's file `path`, which it may read from now on. Needs nothing:
    /// the person named it. (That of a thread has to be open.)
    pub fn program_file(&self, path: &Path) -> Result<PathBuf, Failure> {
        if self.is_thread {
            return self.canonicalize(path);
        }
        let file = self.system.canonicalize(path)?;
        if self.is_restricted() {
            // The first program stays the one that the rest belongs to.
            self.program.get_or_init(|| Program {
                file: Some(file.clone()),
                project: file.parent().and_then(|path| self.starts_in(path)),
            });
        }
        Ok(file)
    }

    fn program(&self) -> &Program {
        self.program.get_or_init(|| {
            let directory = self.system.canonicalize(&self.directory);
            Program {
                file: None,
                project: directory.ok().and_then(|path| self.starts_in(&path)),
            }
        })
    }

    /// The directory of the project of a program in `directory`.
    fn starts_in(&self, directory: &Path) -> Option<PathBuf> {
        let project = self.project_of(directory);
        project.or_else(|| (!self.is_too_wide(directory)).then(|| directory.to_path_buf()))
    }

    /// The `package.json` or `tsconfig.json` of the project the program belongs to: `None` if
    /// `path` is another file. Needs nothing, but is only for finding and reading modules, not for
    /// scripts: what kind of module the program is depends on it.
    pub fn own_manifest(&self, path: &Path, limit: usize) -> Option<io::Result<Vec<u8>>> {
        self.is_own_manifest(path)
            .then(|| self.system.read_start(path, limit))
    }

    /// Whether `path` is the file of [`Self::own_manifest`]. Needs nothing.
    pub fn is_own_manifest(&self, path: &Path) -> bool {
        let project = self.program().project.as_ref();
        project.is_some_and(|project| {
            path.parent() == Some(project)
                && [MANIFEST, "tsconfig.json", "jsconfig.json"]
                    .iter()
                    .any(|name| path.file_name() == Some(OsStr::new(name)))
                && self.system.kind(path) == Some(FileKind::File)
        })
    }

    // ---------- What needs one ----------

    /// The text of a file. Needs [`Need::Read`].
    pub fn read(&self, path: &Path) -> Result<String, Failure> {
        let path = self.reach(Need::Read, path)?;
        Ok(self.system.read(&path)?)
    }

    /// The start of a file. Needs [`Need::Read`].
    pub fn read_start(&self, path: &Path, limit: usize) -> Result<Vec<u8>, Failure> {
        let path = self.reach(Need::Read, path)?;
        Ok(self.system.read_start(&path, limit)?)
    }

    /// What `path` leads to. Needs [`Need::Read`].
    pub fn kind(&self, path: &Path) -> Result<Option<FileKind>, Denied> {
        let path = self.reach(Need::Read, path)?;
        Ok(self.system.kind(&path))
    }

    /// The path of an existing file without links. Needs [`Need::Read`], for where it leads.
    pub fn canonicalize(&self, path: &Path) -> Result<PathBuf, Failure> {
        let path = self.reach(Need::Read, path)?;
        Ok(self.system.canonicalize(&path)?)
    }

    /// [`Self::canonicalize`] as a task. Needs [`Need::Read`], for where it leads.
    pub fn real_path(&self, path: &Path) -> Result<Task<PathBuf>, Failure> {
        let path = self.reach(Need::Read, path)?;
        Ok(self.on_path(move || real_path(&path)))
    }

    /// Sends a signal, or asks whether that would be possible if it is 0. The inner error is the
    /// system's number. Needs [`Need::ChildProcess`], except for this process, which may end
    /// itself anyway.
    pub fn kill(&self, pid: i32, signal: i32) -> Result<Result<(), i32>, Denied> {
        let is_own = u32::try_from(pid) == Ok(std::process::id());
        if !is_own {
            self.need(Need::ChildProcess)?;
        }
        let sent = os::kill(pid, signal);
        // 0 is the group that this process is in.
        if sent.is_ok() && (is_own || pid == 0) {
            self.signals.sent_to_itself(signal);
        }
        Ok(sent)
    }

    /// Makes a [`Job`], which only Windows has. Needs [`Need::ChildProcess`].
    pub fn make_job(&self, name: &str) -> Result<Job, Failure> {
        self.need(Need::ChildProcess)?;
        Ok(Job::new(name)?)
    }

    /// Starts a program, which nothing restricts. Needs [`Need::ChildProcess`].
    pub fn spawn(&self, plan: &Plan) -> Result<Started, Failure> {
        self.need(Need::ChildProcess)?;
        Ok(children::start(plan, |number| self.copy_of(number))?)
    }

    /// Sets the priority of a process (0: this one). The inner error is the system's number.
    /// Needs [`Need::ChildProcess`].
    pub fn set_priority(&self, pid: i32, priority: i32) -> Result<Result<i32, i32>, Denied> {
        self.need(Need::ChildProcess)?;
        Ok(os::priority(pid, Some(priority)))
    }

    // ---------- Permissions ----------

    /// Whether anything is restricted. Needs nothing.
    pub const fn is_restricted(&self) -> bool {
        self.permissions.is_some()
    }

    /// Fails if the script may not do `need` at all. Needs nothing.
    pub fn needs(&self, need: Need) -> Result<(), Denied> {
        self.need(need)
    }

    /// The options that restrict another run as this one (see [`Permissions::options`]). Needs
    /// nothing.
    pub fn restrictions(&self) -> Option<[String; 2]> {
        self.permissions.as_ref().map(Permissions::options)
    }

    /// Whether the script may do `need` with `path`; without one, with everything. Needs nothing.
    pub fn permits(&self, need: Need, path: Option<&Path>) -> bool {
        let Some(permissions) = &self.permissions else {
            return true;
        };
        match (need, path) {
            (Need::Network, _) => permissions.network,
            (Need::Listen, _) => permissions.listen.holds(None),
            (Need::ChildProcess, _) => permissions.child_process,
            (Need::Worker, _) => permissions.worker,
            (_, Some(path)) => self.reach(need, path).is_ok(),
            (Need::Read, None) => permissions.read.contains(&Place::Everywhere),
            (Need::Write, None) => permissions.write.contains(&Place::Everywhere),
        }
    }

    /// The error for a module's file `path` that may not be read. Needs nothing.
    pub fn unread_module(&self, path: &Path) -> Denied {
        let mut denied = self.denied(Need::Read, path, leads_to(&*self.system, path).as_deref());
        // A module comes with others: its package or directory is to be opened, not each file.
        // That is told by the names alone.
        let named = by_name(path);
        if denied.opening.as_ref() == Some(&named) {
            let directory = package_of(&named).or_else(|| named.parent());
            // If it is open already, the file is a link out of it.
            let is_closed = |path: &&Path| self.reach(Need::Read, path).is_err();
            let directory = directory.filter(|path| !self.is_too_wide(path));
            if let Some(directory) = directory.filter(is_closed) {
                denied.opening = Some(directory.to_path_buf());
            }
        }
        denied
    }

    /// Whether `path` is in the project the program belongs to. Needs nothing.
    pub fn is_in_project(&self, path: &Path) -> bool {
        self.own_project(path).is_some()
    }

    /// The path that `path` leads to without links, if the script may do `need` there.
    fn reach(&self, need: Need, path: &Path) -> Result<PathBuf, Denied> {
        self.reach_any(need, path, false)
    }

    /// [`Self::reach`] for what acts on a link itself: only the directory `path` is in is
    /// without links, and the place of the link counts, not where it leads.
    fn reach_entry(&self, need: Need, path: &Path) -> Result<PathBuf, Denied> {
        self.reach_any(need, path, true)
    }

    fn reach_any(&self, need: Need, path: &Path, itself: bool) -> Result<PathBuf, Denied> {
        let Some(permissions) = &self.permissions else {
            return Ok(path.to_path_buf());
        };
        let places = if need == Need::Read {
            &permissions.read
        } else {
            &permissions.write
        };
        // No path at all leads nowhere, which the system says.
        if places.contains(&Place::Everywhere) || path.as_os_str().is_empty() {
            return Ok(path.to_path_buf());
        }
        let real = if itself {
            entry(&*self.system, path)
        } else {
            leads_to(&*self.system, path)
        };
        if let Some(real) = &real {
            if itself && self.links[usize::from(need == Need::Write)].contains(real) {
                return Ok(real.clone());
            }
            let is_own = need == Need::Read && self.program().file.as_ref() == Some(real);
            if is_own || places.iter().any(|place| place.holds(real)) {
                return Ok(real.clone());
            }
        }
        Err(self.denied(need, path, real.as_deref()))
    }

    /// What asks servers. `with_proxies` counts the first time. Needs [`Need::Network`].
    pub fn network(&self, with_proxies: bool) -> Result<Rc<Network>, Failure> {
        self.need(Need::Network)?;
        if let Some(network) = self.network.get() {
            return Ok(Rc::clone(network));
        }
        let network = Rc::new(Network::new(
            self.worker()?,
            Times::default(),
            with_proxies,
        )?);
        Ok(Rc::clone(self.network.get_or_init(|| network)))
    }

    /// What connects to servers. Needs [`Need::Network`].
    pub fn connecting(&self) -> Result<Sockets, Failure> {
        self.need(Need::Network)?;
        Ok(self.sockets()?.clone())
    }

    /// The addresses of `host`. Needs [`Need::Network`], but not for this computer: who asks for
    /// a name tells it to others.
    pub fn look_up(&self, host: String) -> Result<Task<Found>, Failure> {
        if !host.eq_ignore_ascii_case("localhost") {
            self.need(Need::Network)?;
        }
        Ok(Task::on_open(move || {
            Ok(sockets::addresses(&host).map_err(|error| sockets::why_no_address(&error)))
        }))
    }

    /// What asks servers for names. Needs [`Need::Network`].
    pub fn asking(&self) -> Result<Asking, Failure> {
        self.need(Need::Network)?;
        Ok(Asking(self.sockets()?.clone()))
    }

    /// What the system says of the servers that it asks for names. Needs [`Need::Network`]: they
    /// tell where this computer is.
    pub fn name_servers(&self) -> Result<Settings, Denied> {
        self.need(Need::Network)?;
        Ok(resolving::settings())
    }

    /// The names that the system's own list has for an address, if it is there. Needs
    /// [`Need::Network`], as looking up names does, and no more: it is not the script that says
    /// what is read.
    pub fn listed_names(&self, address: IpAddr) -> Result<Task<Option<Vec<String>>>, Failure> {
        self.need(Need::Network)?;
        Ok(Task::on_open(move || Ok(resolving::listed(address))))
    }

    /// The way to the socket at `path`. Needs [`Need::Network`], and [`Need::Read`] and
    /// [`Need::Write`] for `path`: who speaks with a server does what that may do.
    pub fn way(&self, path: &Path) -> Result<Way, Failure> {
        let first = self.may_speak_at(path)?;
        let gone = |need| self.denied(need, path, None);
        let real = self
            .reach(Need::Write, &first)
            .map_err(|_| gone(Need::Write))?;
        // (It leads to another place than before.)
        if real != first && !self.permits(Need::Read, None) {
            return Err(gone(Need::Read).into());
        }
        let is_checked = !(self.permits(Need::Read, None) && self.permits(Need::Write, None));
        Way::new(&real, is_checked)?.ok_or_else(|| gone(Need::Read).into())
    }

    /// Where a server at `path` is, without links, if the script may speak with it.
    fn may_speak_at(&self, path: &Path) -> Result<PathBuf, Denied> {
        self.need(Need::Network)?;
        if !streams::is_file(path) {
            self.need_everywhere(path)?;
        }
        let real = self.reach(Need::Read, path)?;
        self.reach(Need::Write, path)?;
        Ok(real)
    }

    /// Serves at `spot`; `signal` tells of each connection. Needs [`Need::Listen`], and for a
    /// path that for every port, and [`Need::Write`] for the path.
    pub fn listen(
        &self,
        spot: &Spot,
        options: Listening,
        signal: Signal,
    ) -> Result<Listener, Failure> {
        let door = self.door(spot, options)?;
        Ok(self.sockets()?.listen(door, signal)?)
    }

    fn door(&self, spot: &Spot, options: Listening) -> Result<Door, Failure> {
        let (path, modes) = match spot {
            Spot::Port(address, port) => {
                self.may_listen(*port)?;
                return Ok(self.sockets()?.door(*address, *port, options)?);
            }
            Spot::Path(path, modes) => (path, *modes),
            Spot::Shared(shared) => {
                let spot = shared.spot.as_ref();
                let spot = spot.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
                self.may_serve(spot)?;
                let is_path = matches!(spot, Spot::Path(..));
                let socket = shared.take()?;
                let worker = self.sockets()?.worker();
                return Ok(worker.within(|| Door::shared(socket, is_path))?);
            }
        };
        let (real, is_checked) = self.path_to_serve(path)?;
        let worker = self.sockets()?.worker();
        worker
            .within(|| Door::at(&real, options.backlog, modes, is_checked))?
            .ok_or_else(|| self.denied(Need::Write, path, None).into())
    }

    /// Fails unless a server may be at `spot`.
    fn may_serve(&self, spot: &Spot) -> Result<(), Failure> {
        match spot {
            Spot::Port(_, port) => Ok(self.may_listen(*port)?),
            Spot::Path(path, _) => self.path_to_serve(path).map(drop),
            // (Which it was allowed to when it came.)
            Spot::Shared(_) => Err(io::Error::from(io::ErrorKind::InvalidInput).into()),
        }
    }

    /// The socket of a server at `spot`, for other programs (`cluster`). Needs [`Need::Listen`] and
    /// what else [`Self::listen`] does.
    pub fn share(&self, spot: Spot, options: Listening) -> Result<Shared, Failure> {
        match &spot {
            Spot::Port(address, port) => {
                self.may_listen(*port)?;
                let socket = sockets::open_port(*address, *port, options)?;
                Ok(Shared::new(socket, Some(spot)))
            }
            #[cfg(unix)]
            Spot::Path(path, modes) => {
                let (real, is_checked) = self.path_to_serve(path)?;
                let found = socket_files::listen(&real, options.backlog, *modes, is_checked)?;
                let (socket, made) = found.ok_or_else(|| self.denied(Need::Write, path, None))?;
                Ok(Shared::at_path(socket, made, spot))
            }
            _ => Err(io::Error::from(io::ErrorKind::Unsupported).into()),
        }
    }

    /// Fails unless a server may be at `spot`, for whose socket the script is about to ask another
    /// program. Needs [`Need::Listen`] and what else [`Self::listen`] does.
    pub fn may_share(&self, spot: &Spot) -> Result<(), Failure> {
        self.may_serve(spot)
    }

    /// The socket of a server, from another program: only if it listens at `spot`, or wherever it
    /// listens if there is none. Needs [`Need::Listen`] and what else [`Self::listen`] does there.
    pub fn take_server(&self, shared: &Shared, spot: Option<Spot>) -> Result<Shared, Failure> {
        let spot = spot.map_or_else(|| shared.own_spot(), Ok)?;
        self.is_certain(&spot)?;
        self.may_serve(&spot)?;
        Ok(shared.checked(spot)?)
    }

    /// A connection from another program. That may be one that a server took or one to a server,
    /// which the system does not tell. Needs [`Need::Network`], or [`Need::Listen`] for its own
    /// port; with a path, what [`Self::listen`] or [`Self::way`] needs there; and all
    /// files if neither end has a path.
    pub fn take_connection(&self, shared: &Shared) -> Result<sockets::Socket, Failure> {
        let [own, other] = shared.ends()?;
        let is_path = own.as_socket().is_none();
        match own.as_socket() {
            Some(own) if self.may_listen(own.port()).is_ok() => {}
            Some(_) => self.need(Need::Network)?,
            None => {
                let path = sharing::path_of(&own).or_else(|| sharing::path_of(&other));
                let spot = Spot::Path(path.unwrap_or_default(), Modes::OWN);
                self.is_certain(&spot)?;
                if let Spot::Path(path, _) = &spot
                    && self.may_serve(&spot).is_err()
                {
                    self.may_speak_at(path)?;
                }
            }
        }
        let sockets = self.sockets()?;
        let socket = shared.take()?;
        let stream = sockets
            .worker()
            .within(|| streams::Stream::of(socket, is_path))?;
        Ok(sockets.socket_of(Some(stream)))
    }

    /// Fails unless all files are open or `spot` has a whole path: what another program calls so
    /// may be anywhere else.
    fn is_certain(&self, spot: &Spot) -> Result<(), Denied> {
        match spot {
            Spot::Path(path, _) if !path.is_absolute() => self.need_everywhere(path),
            _ => Ok(()),
        }
    }

    /// Where the socket of a server at `path` really is, and whether that has to be checked when
    /// it is made.
    fn path_to_serve(&self, path: &Path) -> Result<(PathBuf, bool), Failure> {
        if !self.permits(Need::Listen, None) {
            return Err(Failure::Denied(Denied {
                path: Some(path.to_path_buf()),
                ..self.refused(Need::Listen)
            }));
        }
        if !streams::is_file(path) {
            self.need_everywhere(path)?;
        }
        // Where a link leads must be open, though none is followed: there would be the file.
        self.reach(Need::Write, path)?;
        let real = self.reach_entry(Need::Write, path)?;
        Ok((real, !self.permits(Need::Write, None)))
    }

    /// Fails unless all files may be read and changed: `path` is in no directory that could be
    /// opened for it.
    fn need_everywhere(&self, path: &Path) -> Result<(), Denied> {
        for need in [Need::Read, Need::Write] {
            if !self.permits(need, None) {
                return Err(Denied {
                    path: Some(path.to_path_buf()),
                    opening: Some("*".into()),
                    ..self.refused(need)
                });
            }
        }
        Ok(())
    }

    /// A server of HTTP, as [`Self::listen`] has it. Needs [`Need::Listen`], as that does.
    pub fn serve(
        &self,
        spot: &Spot,
        options: Listening,
        rules: Rules,
        secure: Option<Secure>,
        signal: Signal,
    ) -> Result<Server, Failure> {
        let door = self.door(spot, options)?;
        Ok(Server::new(self.sockets()?, door, rules, secure, signal)?)
    }

    /// The same for streams that the script has already, and hands over one by one. Needs nothing.
    pub fn serve_streams(&self, rules: Rules, signal: Signal) -> Result<Server, Failure> {
        Ok(Server::without_door(self.sockets()?, rules, signal))
    }

    fn may_listen(&self, port: u16) -> Result<(), Denied> {
        let named = Some(port).filter(|port| *port != 0);
        let ports = self.permissions.as_ref().map(|all| &all.listen);
        if ports.is_some_and(|ports| !ports.holds(named)) {
            return Err(Denied {
                port: named,
                ..self.refused(Need::Listen)
            });
        }
        Ok(())
    }

    /// A socket for datagrams, of which `signal` tells what comes. Needs [`Need::Listen`] for the
    /// port that the script names. For one that the system picks because the script sends without
    /// having said where, it needs [`Need::Network`], and hears only those it has sent to unless
    /// it may listen anywhere.
    pub fn datagrams(
        &self,
        berth: Berth,
        options: Options,
        signal: Signal,
    ) -> Result<Datagrams, Failure> {
        let hears_all = match berth {
            Berth::At(_) => {
                self.may_listen(berth.port())?;
                true
            }
            Berth::Any { .. } => {
                self.need(Need::Network)?;
                self.may_listen(0).is_ok()
            }
        };
        let sockets = self.sockets()?;
        Ok(Datagrams::open(sockets, berth, hears_all, options, signal)?)
    }

    /// What sends datagrams from `socket`. Needs [`Need::Network`], also to answer: anybody can
    /// write any address on what they send.
    pub fn sending(&self, socket: Rc<Datagrams>) -> Result<Sending, Failure> {
        self.need(Need::Network)?;
        Ok(Sending(socket))
    }

    /// Has `socket` speak with `address` alone. Needs [`Need::Network`].
    pub fn connect_datagrams(
        &self,
        socket: &Datagrams,
        address: SocketAddr,
    ) -> Result<(), Failure> {
        self.need(Need::Network)?;
        Ok(socket.connect(address)?)
    }

    /// Sets something of `socket`. Needs [`Need::Network`] to send to all in a network, and
    /// otherwise nothing.
    pub fn set_datagrams(
        &self,
        socket: &Datagrams,
        what: Setting,
        value: u32,
    ) -> Result<(), Failure> {
        if matches!(what, Setting::Broadcast) {
            self.need(Need::Network)?;
        }
        Ok(socket.set(what, value)?)
    }

    /// Has `socket` join a group. Needs [`Need::Network`], as others are told, and
    /// [`Need::Listen`] for its port, as it hears all who send to the group.
    pub fn join_group(&self, socket: &Datagrams, group: &Group) -> Result<(), Failure> {
        self.need(Need::Network)?;
        self.may_listen(socket.port)?;
        Ok(socket.join(group, true)?)
    }

    /// Has `socket` leave a group. Needs nothing.
    pub fn leave_group(socket: &Datagrams, group: &Group) -> io::Result<()> {
        socket.join(group, false)
    }

    /// How many bytes wait to be sent, outside of the script's memory. Needs nothing.
    pub fn unsent(&self) -> usize {
        self.sockets.get().map_or(0, Sockets::held)
    }

    fn sockets(&self) -> io::Result<&Sockets> {
        if self.sockets.get().is_none() {
            let sockets = Sockets::new(self.worker()?);
            return Ok(self.sockets.get_or_init(|| sockets));
        }
        self.sockets
            .get()
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    fn worker(&self) -> io::Result<Rc<Worker>> {
        if let Some(worker) = self.worker.get() {
            return Ok(Rc::clone(worker));
        }
        let worker = Rc::new(Worker::new()?);
        Ok(Rc::clone(self.worker.get_or_init(|| worker)))
    }

    fn need(&self, need: Need) -> Result<(), Denied> {
        if self.permits(need, None) {
            return Ok(());
        }
        Err(self.refused(need))
    }

    fn refused(&self, need: Need) -> Denied {
        Denied {
            need,
            path: None,
            opening: None,
            port: None,
            by_settings: self.by_settings(),
        }
    }

    /// The error for `path`, which leads to `real`. Scripts see it, so it does not tell where a
    /// link leads or what is in a closed directory: only that something is in the program's own
    /// project. Opening the path that was asked for is as good, since places follow links.
    fn denied(&self, need: Need, path: &Path, real: Option<&Path>) -> Denied {
        let own = real.and_then(|real| self.own_project(real));
        Denied {
            need,
            path: Some(path.to_path_buf()),
            opening: Some(own.unwrap_or_else(|| by_name(path))),
            port: None,
            by_settings: self.by_settings(),
        }
    }

    fn by_settings(&self) -> bool {
        self.permissions.as_ref().is_some_and(|p| p.by_settings)
    }

    /// The directory of the program's project, if `path` is there.
    fn own_project(&self, path: &Path) -> Option<PathBuf> {
        let project = self.program().project.as_ref()?;
        path.starts_with(project).then(|| project.clone())
    }

    /// The nearest directory from `directory` up that has a `package.json`, unless that is too
    /// wide to open.
    fn project_of(&self, directory: &Path) -> Option<PathBuf> {
        let mut above = directory
            .ancestors()
            .take_while(|path| !self.is_too_wide(path));
        let found =
            above.find(|path| self.system.kind(&path.join(MANIFEST)) == Some(FileKind::File));
        found.map(Path::to_path_buf)
    }

    /// Whether `directory` is the home directory or holds it, or is a root.
    fn is_too_wide(&self, directory: &Path) -> bool {
        let home = self.permissions.as_ref().and_then(|p| p.home.as_ref());
        directory.parent().is_none() || home.is_some_and(|home| home.starts_with(directory))
    }
}

/// `path` without `.` and `..`, going by its names alone.
fn by_name(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                plain.pop();
            }
            part => plain.push(part),
        }
    }
    plain
}

/// The directory of the package that `path` is in: the one after the first `node_modules` in it,
/// or that itself.
fn package_of(path: &Path) -> Option<&Path> {
    let inside: Vec<_> = path.ancestors().collect();
    let modules = inside
        .iter()
        .rposition(|path| path.ends_with(NODE_MODULES))?;
    let name = modules.checked_sub(1).map(|at| inside[at]);
    let is_scope = |path: &Path| {
        let name = path.file_name().unwrap_or_default();
        name.as_encoded_bytes().starts_with(b"@")
    };
    match name {
        Some(scope) if is_scope(scope) => {
            Some(modules.checked_sub(2).map_or(scope, |at| inside[at]))
        }
        name => Some(name.unwrap_or(inside[modules])),
    }
}

/// Where `path` leads without links: the file, or for one that is not there where it would be
/// created. `None` if that cannot be told, as for a circle of links, or if a name in it means
/// something else to Windows.
///
/// (Another process can change a link after this.)
fn leads_to(system: &dyn System, path: &Path) -> Option<PathBuf> {
    if path.as_os_str().len() > MAX_PATH || !has_plain_names(path) {
        return None;
    }
    let mut path = path.to_path_buf();
    // What follows `path`, from the end.
    let mut rest: Vec<PathBuf> = Vec::new();
    let mut links = 0;
    loop {
        if let Ok(mut real) = system.canonicalize(&path) {
            real.extend(rest.iter().rev());
            return Some(real);
        }
        // A link to nothing leads there all the same.
        if let Some(target) = system.link(&path) {
            links += 1;
            if links > MAX_LINKS {
                return None;
            }
            // From where the link really is: on Windows, `..` goes by name.
            let above = path.parent()?;
            let above = system.canonicalize(above).unwrap_or_else(|_| above.into());
            path = above.join(target);
            if !has_plain_names(&path) {
                return None;
            }
            continue;
        }
        // None for `..`: the parent of what is not there.
        rest.push(path.file_name()?.into());
        path = path.parent()?.to_path_buf();
    }
}

/// Where `path` itself is, without links above it. A path that ends in `/`, `.` or `..` means what
/// it leads to.
fn entry(system: &dyn System, path: &Path) -> Option<PathBuf> {
    let bytes = path.as_os_str().as_encoded_bytes();
    let ends_in = |end: u8| match bytes.strip_suffix(&[end]) {
        Some(rest) if end == b'.' => rest
            .last()
            .is_none_or(|&b| std::path::is_separator(b.into())),
        rest => rest.is_some(),
    };
    let is_unnamed = ends_in(b'/') || ends_in(b'.') || cfg!(windows) && ends_in(b'\\');
    if is_unnamed || path.file_name().is_none() {
        return leads_to(system, path);
    }
    if !has_plain_names(path) {
        return None;
    }
    let name = path.file_name()?;
    leads_to(system, path.parent()?).map(|above| above.join(name))
}

/// Whether every name in `path` means itself wherever it stands. On Windows, two kinds do not:
///
/// * `\\?\C:\in/../out` has `in/../out` as the name of a file, but `C:\in/../out` is `C:\out`.
/// * Blanks and points at the end count or not, depending on what follows: `in\.. ` is `in`, but
///   `in\.. \out` is no `in\out`.
///
/// So the parts of such a path say nothing about the whole.
fn has_plain_names(path: &Path) -> bool {
    !cfg!(windows)
        || path.components().all(|part| match part {
            Component::Normal(name) => is_plain_name(name),
            _ => true,
        })
}

#[cfg(test)]
mod tests;
