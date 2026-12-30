//! Programs that scripts start, and the pipes to them.
//!
//! A thread for each of them waits for its end, and one for each pipe that is used reads or writes
//! a piece when the script asks. So a program that writes without end has to wait, and what it
//! wrote takes no memory here. What a pipe has room for is written at once, without its thread.

#![allow(clippy::disallowed_types)] // Only the machine starts programs, after it asked for the permission.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::Builder;
use std::time::{Duration, Instant};

use switchy_process::{ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};

use super::channel::{Channel, Messages};
use super::disk::Handle;
#[cfg(unix)]
use super::sharing;
use super::sharing::{Guest, Guests};
use super::tasks::Reply;

/// The threads here do next to nothing.
const STACK: usize = 128 * 1024;

/// At most as much is read at once: what a pipe holds on Linux.
const PIECE: usize = 65536;

/// How often [`Started::finish`] looks whether the script has to end.
const WAIT: Duration = Duration::from_millis(20);

/// What one of the standard streams of a program leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leads {
    /// To the script.
    Here,
    Nowhere,
    /// To an open file of the script; 0 to 2 are its own streams.
    To(i32),
}

/// `SIGKILL`
pub const KILL: i32 = 9;

/// A program to start.
#[allow(clippy::struct_excessive_bools)] // Independent of each other.
#[derive(Debug)]
pub struct Plan {
    pub file: String,
    /// The name it is told it has.
    #[cfg_attr(not(unix), expect(dead_code, reason = "only Unix tells one"))]
    pub name: String,
    pub args: Vec<String>,
    /// All of it.
    pub env: Vec<(String, String)>,
    pub directory: PathBuf,
    /// In a group of its own, which signals from the terminal do not reach.
    pub is_detached: bool,
    /// Without a window.
    #[cfg_attr(not(windows), expect(dead_code, reason = "windows are for Windows"))]
    pub is_hidden: bool,
    /// Its arguments are for the command line as they are.
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "elsewhere there is no command line")
    )]
    pub is_verbatim: bool,
    #[cfg_attr(not(unix), expect(dead_code, reason = "only Unix has these"))]
    pub user: Option<u32>,
    #[cfg_attr(not(unix), expect(dead_code, reason = "only Unix has these"))]
    pub group: Option<u32>,
    pub streams: [Leads; 3],
    /// Whether it is this program again, as far as that is known.
    pub is_own: bool,
    /// How the messages of its channel to the script are written, if it has one.
    pub channel: Option<Messages>,
}

/// How a program ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct End {
    pub code: Option<i64>,
    /// The number of the signal that ended it.
    pub signal: Option<i32>,
}

/// A program that was started.
pub struct Child {
    pub id: u32,
    life: Arc<Life>,
}

/// What [`Machine::spawn`] started: it, its pipes, and what tells of its end.
pub struct Started {
    pub child: Child,
    pub pipes: [Option<Pipe>; 3],
    pub end: Ending,
    pub channel: Option<Channel>,
}

type Tell = Box<dyn FnOnce(io::Result<End>) + Send>;

/// Tells of the end of a program, once.
pub struct Ending(Sender<Tell>);

impl Ending {
    pub fn tell(self, tell: impl FnOnce(io::Result<End>) + Send + 'static) {
        // If the thread is gone, so is what `tell` holds: a reply then says so.
        let _ = self.0.send(Box::new(tell));
    }
}

fn locked<T>(it: &Mutex<T>) -> MutexGuard<'_, T> {
    it.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A program between its start and the moment when the system forgets it. Signals go to its
/// number, which another program may have after that.
struct Life {
    id: u32,
    /// Until it is over.
    child: Mutex<Option<switchy_process::Child>>,
    /// The signal it was ended with, where the system knows none.
    #[cfg(not(unix))]
    signal: std::sync::atomic::AtomicI32,
}

impl Life {
    fn new(child: switchy_process::Child) -> Self {
        Self {
            id: child.id(),
            child: Mutex::new(Some(child)),
            #[cfg(not(unix))]
            signal: std::sync::atomic::AtomicI32::new(0),
        }
    }
}

#[cfg(unix)]
impl Life {
    fn signal(&self, signal: i32) -> Result<(), i32> {
        // It stays locked until the signal is sent.
        let child = locked(&self.child);
        let id = i32::try_from(self.id).ok().filter(|_| child.is_some());
        id.map_or(Err(-rustix::io::Errno::SRCH.raw_os_error()), |id| {
            super::os::kill(id, signal)
        })
    }

    /// Waits for the end.
    fn wait(&self) -> io::Result<End> {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        use switchy_process::unix::ExitStatusExt as _;
        if let Some(id) = i32::try_from(self.id).ok().and_then(Pid::from_raw) {
            // It stays known until nobody can send it a signal any longer. An error is told
            // below again.
            let how = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
            let _ = rustix::io::retry_on_intr(|| waitid(WaitId::Pid(id), how));
        }
        let mut child = locked(&self.child);
        let status = child.as_mut().map(switchy_process::Child::wait);
        *child = None;
        drop(child);
        let status: ExitStatus = status.ok_or(io::ErrorKind::NotFound)??;
        Ok(End {
            code: status.code().map(i64::from),
            signal: status.signal(),
        })
    }
}

#[cfg(not(unix))]
impl Life {
    fn signal(&self, signal: i32) -> Result<(), i32> {
        // As in Node, what is no signal that ends programs there is taken for `SIGKILL`.
        let signal = if matches!(signal, 0 | 2 | 3 | 15) {
            signal
        } else {
            9
        };
        // `ESRCH` and `UNKNOWN` of libuv there.
        let mut child = locked(&self.child);
        let sent = match (child.as_mut(), signal) {
            (None, _) => Err(-4040),
            (Some(_), 0) => Ok(()),
            (Some(child), _) => child.kill().map_err(|_| -4094),
        };
        if sent.is_ok() && signal != 0 {
            self.signal.store(signal, Ordering::Relaxed);
        }
        drop(child);
        sent
    }

    /// Waits for the end, in a way that lets it be ended meanwhile.
    fn wait(&self) -> io::Result<End> {
        let mut time = Duration::from_millis(1);
        loop {
            let mut child = locked(&self.child);
            let running = child.as_mut().ok_or(io::ErrorKind::NotFound)?;
            let Some(status) = running.try_wait()? else {
                drop(child);
                std::thread::sleep(time);
                time = (time * 2).min(Duration::from_millis(16));
                continue;
            };
            *child = None;
            drop(child);
            let signal = self.signal.load(Ordering::Relaxed);
            let status: ExitStatus = status;
            return Ok(End {
                code: status.code().map(|code| i64::from(code.cast_unsigned())),
                signal: (signal != 0).then_some(signal),
            });
        }
    }
}

impl Child {
    /// Sends a signal, or asks whether that would be possible if it is 0. The error is the
    /// system's number. It never reaches another program that has the same number later.
    pub fn signal(&self, signal: i32) -> Result<(), i32> {
        self.life.signal(signal)
    }
}

/// How often the thread of a full channel looks again at once, since who reads a large message is
/// quick, and then after a pause.
#[cfg(windows)]
const QUICK: u32 = 200;

/// The pause then, which grows: a program that never reads costs next to nothing.
#[cfg(windows)]
fn pause(tries: u32) {
    match tries.checked_sub(QUICK) {
        None => std::thread::yield_now(),
        Some(more) => std::thread::sleep(Duration::from_millis(1 << more.min(3))),
    }
}

/// This side of a pipe.
enum Side {
    In(Arc<ChildStdin>),
    Out(ChildStdout),
    Err(ChildStderr),
    /// A channel, which goes both ways, and what comes over it along with bytes.
    #[cfg(unix)]
    Channel(Arc<UnixStream>, Arc<Guests>),
    /// The two pipes that are one.
    #[cfg(windows)]
    Reader(io::PipeReader),
    #[cfg(windows)]
    Writer(Arc<io::PipeWriter>),
}

impl Side {
    /// Reads once, nothing at the end. An error when nobody wants it any longer.
    fn read(&mut self, quit: &AtomicBool) -> io::Result<Vec<u8>> {
        loop {
            self.wait(quit, false)?;
            // Only now: many programs may be quiet for long.
            let mut piece = vec![0; PIECE];
            let read = match self {
                Self::In(_) => return Err(io::ErrorKind::Unsupported.into()),
                Self::Out(pipe) => pipe.read(&mut piece),
                Self::Err(pipe) => pipe.read(&mut piece),
                #[cfg(unix)]
                Self::Channel(socket, guests) => guests.read(socket, &mut piece),
                #[cfg(windows)]
                Self::Reader(pipe) => pipe.read(&mut piece),
                #[cfg(windows)]
                Self::Writer(_) => return Err(io::ErrorKind::Unsupported.into()),
            };
            match read {
                Err(error) if is_passing(&error) => {}
                // What Windows says when all that wrote are gone.
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(Vec::new()),
                // Of a channel, when the other end was closed before it read all.
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {
                    return Ok(Vec::new());
                }
                read => {
                    piece.truncate(read?);
                    piece.shrink_to_fit();
                    return Ok(piece);
                }
            }
        }
    }

    /// Writes all of it, with `guest` along.
    fn write(
        &mut self,
        mut bytes: &[u8],
        #[cfg_attr(not(unix), allow(unused_mut, unused_variables))] mut guest: Guest,
        quit: &AtomicBool,
    ) -> io::Result<()> {
        #[cfg(windows)]
        let mut tries = 0;
        while !bytes.is_empty() {
            self.wait(quit, true)?;
            let written = match self {
                Self::In(pipe) => (&**pipe).write(bytes),
                #[cfg(unix)]
                Self::Channel(socket, _) => write_along(socket, bytes, &guest),
                #[cfg(windows)]
                Self::Writer(pipe) => (&**pipe).write(bytes),
                _ => return Err(io::ErrorKind::Unsupported.into()),
            };
            match written {
                // It is full, and nothing tells when there is room again.
                #[cfg(windows)]
                Ok(0) if matches!(self, Self::Writer(_)) => {
                    pause(tries);
                    tries = tries.saturating_add(1);
                }
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => {
                    // It went with the first of them.
                    #[cfg(unix)]
                    drop(guest.take());
                    bytes = bytes.get(count..).unwrap_or_default();
                    #[cfg(windows)]
                    (tries = 0);
                }
                Err(error) if is_passing(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Waits until there is something to do, as long as somebody wants it.
    #[cfg(unix)]
    fn wait(&self, quit: &AtomicBool, writes: bool) -> io::Result<()> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let moment = Timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        loop {
            let file = match self {
                Self::In(pipe) => PollFd::new(pipe, PollFlags::OUT),
                Self::Out(pipe) => PollFd::new(pipe, PollFlags::IN),
                Self::Err(pipe) => PollFd::new(pipe, PollFlags::IN),
                Self::Channel(socket, _) if writes => PollFd::new(&**socket, PollFlags::OUT),
                Self::Channel(socket, _) => PollFd::new(&**socket, PollFlags::IN),
            };
            let ready = poll(&mut [file], Some(&moment));
            if quit.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            match ready {
                Ok(0) | Err(rustix::io::Errno::INTR) => {}
                ready => return Ok(ready.map(drop)?),
            }
        }
    }

    /// There, reading and writing wait themselves.
    #[cfg(not(unix))]
    #[allow(clippy::unused_self)] // As on Unix.
    fn wait(&self, quit: &AtomicBool, _writes: bool) -> io::Result<()> {
        if quit.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
}

/// Writes once, with `guest` along if there is one.
#[cfg(unix)]
fn write_along(channel: &UnixStream, bytes: &[u8], guest: &Guest) -> io::Result<usize> {
    guest.as_ref().map_or_else(
        || (&*channel).write(bytes),
        |guest| sharing::write_with(channel, bytes, guest),
    )
}

/// Whether it is no error of the pipe, but to be tried again.
fn is_passing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

enum Job {
    Read(Reply<Vec<u8>>),
    Write(Vec<u8>, Guest, Reply<()>),
    WriteUnheard(Vec<u8>),
}

/// What a pipe does.
enum Use {
    /// Nothing yet.
    Idle(Side),
    /// A thread reads or writes it.
    Used(Sender<Job>),
    Closed,
}

/// What is written to without its thread.
enum Direct {
    In(Arc<ChildStdin>),
    #[cfg(unix)]
    Channel(Arc<UnixStream>),
    #[cfg(windows)]
    Channel(Arc<io::PipeWriter>),
}

/// A pipe to a program, or one way of a channel. It is closed when this is gone, and a channel
/// both ways.
pub struct Pipe {
    state: RefCell<Use>,
    quit: Arc<AtomicBool>,
    /// To write without waiting, where that is possible.
    direct: Option<Direct>,
    /// How many pieces the thread has yet to write.
    unwritten: Arc<AtomicUsize>,
    /// Of a channel: what may come along with bytes.
    pub guests: Arc<Guests>,
}

impl Pipe {
    fn new(side: Side) -> Self {
        let direct = match &side {
            Side::In(pipe) if gives_up(pipe) => Some(Direct::In(Arc::clone(pipe))),
            #[cfg(unix)]
            Side::Channel(socket, _) => Some(Direct::Channel(Arc::clone(socket))),
            // Else the last message before the end would be lost, which its thread has yet to write.
            #[cfg(windows)]
            Side::Writer(pipe) if super::channel::wait_no_longer(pipe).is_ok() => {
                Some(Direct::Channel(Arc::clone(pipe)))
            }
            _ => None,
        };
        let guests = match &side {
            #[cfg(unix)]
            Side::Channel(_, guests) => Arc::clone(guests),
            _ => Arc::default(),
        };
        Self {
            state: RefCell::new(Use::Idle(side)),
            quit: Arc::default(),
            direct,
            unwritten: Arc::default(),
            guests,
        }
    }

    /// What reads from a channel, and what writes to it.
    #[cfg(unix)]
    pub fn both(channel: Channel) -> [Self; 2] {
        let socket = Arc::new(channel.socket);
        [Arc::clone(&socket), socket].map(|socket| Self::new(Side::Channel(socket, Arc::default())))
    }

    #[cfg(windows)]
    pub fn both(channel: Channel) -> [Self; 2] {
        let writer = Arc::new(channel.writer);
        [Side::Reader(channel.reader), Side::Writer(writer)].map(Self::new)
    }

    #[cfg(not(any(unix, windows)))]
    #[allow(clippy::missing_const_for_fn, clippy::needless_pass_by_value)] // As on Unix.
    pub fn both(channel: Channel) -> [Self; 2] {
        match channel.nothing {}
    }

    /// Reads the next piece, which is empty at the end.
    pub fn read(&self, reply: Reply<Vec<u8>>) {
        self.ask(Job::Read(reply));
    }

    /// Writes all of it, with `guest` along if it is a channel.
    pub fn write(&self, bytes: Vec<u8>, guest: Guest, reply: Reply<()>) {
        self.unwritten.fetch_add(1, Ordering::Relaxed);
        self.ask(Job::Write(bytes, guest, reply));
    }

    /// Writes what there is room for now and returns how much that was: nothing while something
    /// else has yet to be written before it. [`Pipe::write`] tells of errors.
    ///
    /// If anything was written, so was `guest`.
    #[cfg_attr(not(unix), allow(clippy::trivially_copy_pass_by_ref))]
    pub fn write_now(
        &self,
        bytes: &[u8],
        #[cfg_attr(not(unix), allow(unused_variables))] guest: &Guest,
    ) -> usize {
        // What the thread wrote before is in the pipe then.
        if self.unwritten.load(Ordering::Acquire) > 0 {
            return 0;
        }
        let written = match &self.direct {
            Some(Direct::In(pipe)) => (&**pipe).write(bytes),
            #[cfg(unix)]
            Some(Direct::Channel(channel)) => write_along(channel, bytes, guest),
            #[cfg(windows)]
            Some(Direct::Channel(channel)) => (&**channel).write(bytes),
            None => Ok(0),
        };
        written.unwrap_or(0)
    }

    /// Writes all of it. Nobody hears whether that worked.
    pub fn write_unheard(&self, mut bytes: Vec<u8>) {
        bytes.drain(..self.write_now(&bytes, &None));
        if !bytes.is_empty() {
            self.unwritten.fetch_add(1, Ordering::Relaxed);
            self.ask(Job::WriteUnheard(bytes));
        }
    }

    fn side(self) -> Option<Side> {
        match self.state.replace(Use::Closed) {
            Use::Idle(side) => Some(side),
            Use::Used(_) | Use::Closed => None,
        }
    }

    /// (What is dropped here says so itself: a reply tells an error then.)
    fn ask(&self, job: Job) {
        let mut state = self.state.borrow_mut();
        if matches!(*state, Use::Idle(_))
            && let Use::Idle(side) = std::mem::replace(&mut *state, Use::Closed)
        {
            let (send, jobs) = channel();
            let quit = Arc::clone(&self.quit);
            let unwritten = Arc::clone(&self.unwritten);
            if thread("pipe", move || serve(side, &jobs, &quit, &unwritten)).is_ok() {
                *state = Use::Used(send);
            }
        }
        if let Use::Used(jobs) = &*state {
            let _ = jobs.send(job);
        }
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
        #[cfg(unix)]
        if let Some(Direct::Channel(socket)) = &self.direct {
            // Now, though a thread may still have it. Wakes that thread.
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn thread(name: &str, act: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let builder = Builder::new().name(format!("bmux-js-{name}"));
    builder.stack_size(STACK).spawn(act).map(drop)
}

/// Does what a pipe is asked for, until it is closed.
fn serve(mut side: Side, jobs: &Receiver<Job>, quit: &AtomicBool, unwritten: &AtomicUsize) {
    for job in jobs {
        match job {
            Job::Read(reply) => reply.send(side.read(quit)),
            Job::Write(bytes, guest, reply) => {
                let written = side.write(&bytes, guest, quit);
                // Before the script hears of it and writes more.
                unwritten.fetch_sub(1, Ordering::Release);
                reply.send(written);
            }
            Job::WriteUnheard(bytes) => {
                let _ = side.write(&bytes, None, quit);
                unwritten.fetch_sub(1, Ordering::Release);
            }
        }
    }
}

/// Starts of programs come one after another: see [`super::channel::open`].
static STARTS: Mutex<()> = Mutex::new(());

/// Holds up the starts of programs, which would inherit what is open for a moment.
#[cfg(target_vendor = "apple")]
pub(super) fn alone() -> MutexGuard<'static, ()> {
    locked(&STARTS)
}

/// Starts a program. `file` gives a file for each of its streams that leads to one.
pub(super) fn start(plan: &Plan, file: impl Fn(i32) -> io::Result<Handle>) -> io::Result<Started> {
    let mut command = Command::new(&plan.file);
    // Where the script is, not this process.
    command.current_dir(&plan.directory).env_clear();
    command.envs(environment(&plan.env));
    let stream = |at: usize| -> io::Result<Stdio> {
        Ok(match plan.streams[at] {
            Leads::Here => Stdio::piped(),
            Leads::Nowhere => Stdio::null(),
            Leads::To(number) if usize::try_from(number) == Ok(at) => Stdio::inherit(),
            Leads::To(number) => file(number)?.into(),
        })
    };
    command
        .stdin(stream(0)?)
        .stdout(stream(1)?)
        .stderr(stream(2)?);
    adjust(&mut command, plan);
    let (give, taken) = channel::<Arc<Life>>();
    let (tells, told) = channel::<Tell>();
    // First: a program that nobody can wait for must not run.
    thread("child", move || {
        let Ok(life) = taken.recv() else {
            return;
        };
        let end = life.wait();
        if let Ok(tell) = told.recv() {
            tell(end);
        }
    })?;
    let alone = locked(&STARTS);
    let (channel, theirs) = open_channel(&mut command, plan)?.unzip();
    let started = command.spawn();
    drop(theirs);
    drop(alone);
    let mut child = started?;
    let input = child.stdin.take();
    if let Some(input) = &input {
        make_ready(input);
    }
    let pipes = [
        input.map(|input| Side::In(Arc::new(input))),
        child.stdout.take().map(Side::Out),
        child.stderr.take().map(Side::Err),
    ];
    let life = Arc::new(Life::new(child));
    // The thread waits for it.
    let _ = give.send(Arc::clone(&life));
    Ok(Started {
        child: Child { id: life.id, life },
        pipes: pipes.map(|side| side.map(Pipe::new)),
        end: Ending(tells),
        channel,
    })
}

/// The channel, and the end of the program, which has to be closed once it was started.
#[cfg(any(unix, windows))]
fn open_channel(
    command: &mut Command,
    plan: &Plan,
) -> io::Result<Option<(Channel, impl Sized + use<>)>> {
    let is_own = plan.is_own;
    let open = |messages| super::channel::open(command, messages, is_own);
    plan.channel.map(open).transpose()
}

#[cfg(not(any(unix, windows)))]
fn open_channel(
    _command: &mut Command,
    plan: &Plan,
) -> io::Result<Option<(Channel, std::fs::File)>> {
    if plan.channel.is_some() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(None)
}

/// Has writing give up rather than wait, so that a pipe nobody reads can be closed. The program
/// has the other side, which stays as it is.
#[cfg(unix)]
fn make_ready(input: &ChildStdin) {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    // If that fails, writing waits.
    if let Ok(flags) = fcntl_getfl(input) {
        let _ = fcntl_setfl(input, flags | OFlags::NONBLOCK);
    }
}

#[cfg(not(unix))]
const fn make_ready(_input: &ChildStdin) {}

/// Whether writing gives up rather than wait.
#[cfg(unix)]
fn gives_up(input: &ChildStdin) -> bool {
    use rustix::fs::{OFlags, fcntl_getfl};
    fcntl_getfl(input).is_ok_and(|flags| flags.contains(OFlags::NONBLOCK))
}

#[cfg(not(unix))]
const fn gives_up(_input: &ChildStdin) -> bool {
    false
}

/// The variables, each as the system has it if it is not changed: scripts see text, which not
/// all of them are.
fn environment(all: &[(String, String)]) -> Vec<(OsString, OsString)> {
    let own: BTreeMap<_, _> = std::env::vars_os()
        .map(|(name, value)| {
            let shown = (lossy(&name), lossy(&value));
            (shown, (name, value))
        })
        .collect();
    let mut all: Vec<_> = all
        .iter()
        .map(|pair| {
            let known = own.get(pair).cloned();
            known.unwrap_or_else(|| (pair.0.clone().into(), pair.1.clone().into()))
        })
        .collect();
    if cfg!(windows) {
        // Programs do not start without some of these.
        for name in [
            "HOMEDRIVE",
            "HOMEPATH",
            "LOGONSERVER",
            "PATH",
            "SYSTEMDRIVE",
            "SYSTEMROOT",
            "TEMP",
            "USERDOMAIN",
            "USERNAME",
            "USERPROFILE",
            "WINDIR",
        ] {
            let is_there = all.iter().any(|(one, _)| one.eq_ignore_ascii_case(name));
            if let (false, Some(value)) = (is_there, std::env::var_os(name)) {
                all.push((name.into(), value));
            }
        }
    }
    all
}

fn lossy(text: &OsStr) -> String {
    text.to_string_lossy().into_owned()
}

#[cfg(unix)]
fn adjust(command: &mut Command, plan: &Plan) {
    use switchy_process::unix::CommandExt as _;
    command.args(&plan.args).arg0(&plan.name);
    if plan.is_detached {
        command.process_group(0);
    }
    if let Some(user) = plan.user {
        command.uid(user);
    }
    if let Some(group) = plan.group {
        command.gid(group);
    }
}

#[cfg(windows)]
fn adjust(command: &mut Command, plan: &Plan) {
    use switchy_process::windows::CommandExt as _;
    /// `CREATE_NO_WINDOW`
    const HIDDEN: u32 = 0x0800_0000;
    /// `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`
    const DETACHED: u32 = 0x0000_0208;
    if plan.is_verbatim {
        for text in &plan.args {
            command.raw_arg(text);
        }
    } else {
        command.args(&plan.args);
    }
    let flags = if plan.is_detached {
        DETACHED
    } else if plan.is_hidden {
        HIDDEN
    } else {
        0
    };
    command.creation_flags(flags);
}

#[cfg(not(any(unix, windows)))]
fn adjust(command: &mut Command, plan: &Plan) {
    command.args(&plan.args);
}

/// How far a program goes that the script waits for.
#[derive(Debug, Default)]
pub struct Bounds {
    pub time: Option<Duration>,
    /// How many bytes it may write.
    pub size: Option<usize>,
    /// What ends it then.
    pub signal: i32,
}

/// Why a program was ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Broken {
    Time,
    Size,
}

/// What a program did that the script waited for.
#[derive(Debug, Default)]
pub struct Whole {
    pub end: End,
    /// What it wrote, if that led here.
    pub written: [Option<Vec<u8>>; 2],
    pub broken: Option<Broken>,
}

enum Event {
    Written(usize, Vec<u8>),
    Closed,
    Ended(io::Result<End>),
}

/// Stops what reads and writes when it is gone.
struct Quits(Arc<AtomicBool>);

impl Drop for Quits {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Started {
    /// Waits for the program: gives it `input`, and keeps what it writes. `ask` hears now and
    /// then how many bytes that is, and says whether the script may go on.
    pub fn finish<S: From<io::Error>>(
        self,
        input: Vec<u8>,
        bounds: &Bounds,
        mut ask: impl FnMut(&Child, usize) -> Result<(), S>,
    ) -> Result<Whole, S> {
        let start = Instant::now();
        let quits = Quits(Arc::default());
        let (send, events) = sync_channel(4);
        let [to, out, err] = self.pipes.map(|pipe| pipe.and_then(Pipe::side));
        let child = &self.child;
        // One that nobody looks after does not go on.
        let help = |act: Box<dyn FnOnce() + Send>| {
            thread("pipe", act).inspect_err(|_| {
                let _ = child.signal(KILL);
            })
        };
        if let Some(mut to) = to {
            let quit = Arc::clone(&quits.0);
            // That it reads no more is no error.
            help(Box::new(move || drop(to.write(&input, None, &quit))))?;
        }
        let mut whole = Whole {
            written: [&out, &err].map(|side| side.as_ref().map(|_| Vec::new())),
            ..Whole::default()
        };
        let mut open = 0_usize;
        for (at, side) in [out, err].into_iter().enumerate() {
            if let Some(side) = side {
                let (quit, send) = (Arc::clone(&quits.0), send.clone());
                help(Box::new(move || collect(side, at, &quit, &send)))?;
                open += 1;
            }
        }
        self.end.tell(move |end| drop(send.send(Event::Ended(end))));
        let mut end = None;
        let mut size = 0_usize;
        loop {
            // What broke off is not read to its end.
            if let Some(end) = end
                && (open == 0 || whole.broken.is_some())
            {
                whole.end = end;
                return Ok(whole);
            }
            ask(child, size)?;
            let left = bounds.time.map(|time| time.saturating_sub(start.elapsed()));
            let is_late = left == Some(Duration::ZERO);
            let is_large = bounds.size.is_some_and(|most| size > most);
            if whole.broken.is_none() && (is_late || is_large) {
                whole.broken = Some(if is_large { Broken::Size } else { Broken::Time });
                quits.0.store(true, Ordering::Relaxed);
                // It may be over already.
                let _ = child.signal(bounds.signal);
                continue;
            }
            let left = left.filter(|_| whole.broken.is_none()).unwrap_or(WAIT);
            match events.recv_timeout(left.min(WAIT)) {
                Ok(Event::Written(at, piece)) => {
                    size += piece.len();
                    if let Some(Some(all)) = whole.written.get_mut(at) {
                        all.extend_from_slice(&piece);
                    }
                }
                Ok(Event::Closed) => open = open.saturating_sub(1),
                Ok(Event::Ended(ended)) => end = Some(ended?),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("nobody tells of its end").into());
                }
            }
        }
    }
}

/// Reads a pipe to its end.
fn collect(mut side: Side, at: usize, quit: &AtomicBool, to: &SyncSender<Event>) {
    while let Ok(piece) = side.read(quit)
        && !piece.is_empty()
    {
        if to.send(Event::Written(at, piece)).is_err() {
            return;
        }
    }
    let _ = to.send(Event::Closed);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Its number may belong to another program by then: here, to this one.
    #[test]
    fn what_is_over_gets_no_signal() {
        let life = Life {
            id: std::process::id(),
            child: Mutex::new(None),
        };
        let gone = -rustix::io::Errno::SRCH.raw_os_error();
        assert_eq!(life.signal(0), Err(gone));
    }
}
