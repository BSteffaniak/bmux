//! The host's side: runs the command a stream asks for (see [`super`]).
use super::records::{Caller, Records};
use super::terminal::{self, Screen};
use super::wire::{Frame, FrameReader, Kind, MAX_DATA, write_frame};
use super::{
    About, Answer, Ask, Ending, INPUT_WINDOW, Refused, Run, Stop, Stopped, Terminal, Why, valid_id,
};
use crate::trust::Role;
use bmux_error::Result;
use bmux_plugin_runtime::rt::io::Duplex;
use bmux_plugin_runtime::rt::process::{Child, Command, ExitStatus, Signal, Stdio};
use bmux_plugin_runtime::rt::{self, time};
use bmux_pty::PtyProcess;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::time::Duration;
use switchy_async::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use switchy_async::sync::{Semaphore, mpsc};
use switchy_thread::sync::Arc;

/// How long a command told to end may take before it is killed.
pub const GRACE: Duration = Duration::from_secs(5);
/// How long a device may take to say what it wants.
const ASK_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a device may take to close its stream once it was told the ending.
/// It reads all that is on the way to it first, over a slow connection too.
const LINGER: Duration = Duration::from_mins(5);
/// How long a killed command's output is read on: what holds it then left the
/// command's process group.
const DRAIN: Duration = Duration::from_secs(1);

/// Variables of the host's bmux that are its own business, as in a pane.
pub(super) const OWN_VARIABLES: [&str; 5] = [
    "BMUX_MANAGED_EXECUTABLE_SHA256",
    "BMUX_MANAGED_TARGET_IDENTITY",
    "BMUX_MANAGED_TARGET_ID",
    "BMUX_MANAGED_IDLE_GRACE_SECONDS",
    "BMUX_SERVER_OWNER_PID",
];

/// Runs commands for others on this machine.
#[derive(Clone)]
pub struct Host {
    records: Arc<Records>,
    refusals: Arc<crate::audit::RefusalLimiter>,
    home: Option<PathBuf>,
}

impl Host {
    /// Commands start in `home`, or where this process is without one.
    #[must_use]
    pub fn new(records: Records, home: Option<PathBuf>) -> Self {
        Self {
            records: Arc::new(records),
            refusals: Arc::default(),
            home,
        }
    }

    #[must_use]
    pub fn records(&self) -> &Records {
        &self.records
    }

    /// Serve the one request `stream` carries, for `caller`. `allowed` says
    /// whether it may run commands.
    ///
    /// Needs [`HostIo::Process`](bmux_plugin_runtime::rt::io::HostIo::Process).
    pub async fn serve(
        &self,
        stream: impl Duplex,
        caller: &Caller,
        allowed: std::result::Result<(), Refused>,
    ) {
        if let Err(error) = self.answer(stream, caller, allowed).await {
            switchy_log::debug!(error = %error, "remote.command.stream_ended");
        }
    }

    async fn answer(
        &self,
        stream: impl Duplex,
        caller: &Caller,
        allowed: std::result::Result<(), Refused>,
    ) -> Result<()> {
        let (read, mut write) = super::halves::split(stream);
        let mut read = FrameReader::new(read);
        let ask = time::timeout(ASK_TIMEOUT, read.read())
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
        if ask.kind != Kind::Ask {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        let ask = match ask.parse() {
            Ok(Ask::Run(run)) => Ok((run, None)),
            Ok(Ask::Terminal { run, terminal }) => Ok((run, Some(terminal))),
            other => Err(other),
        };
        let ask = match ask {
            Ok((run, terminal)) => {
                match self.start(&run, terminal.as_ref(), caller, allowed).await {
                    Ok(started) => return self.run(started, &run.id, caller, read, write).await,
                    Err(refused) => {
                        return answered(&mut write, &Answer::Refused(refused)).await;
                    }
                }
            }
            Err(ask) => ask,
        };
        let answer = match ask {
            Ok(Ask::Outcome { id }) => {
                let (host, key) = (self.clone(), caller.key.clone());
                match blocking(move || host.records.outcome(&key, &id)).await {
                    Ok(outcome) => Answer::Outcome { outcome },
                    Err(error) => Answer::Refused(no_record(&error)),
                }
            }
            Ok(Ask::About) => Answer::About(about(allowed.is_ok(), Some(caller.role))),
            _ => Answer::Refused(Refused::new(
                Why::Invalid,
                "the host does not understand the request; a newer bmux may be needed there",
            )),
        };
        answered(&mut write, &answer).await
    }

    /// Start `run`, on `terminal` if it is to have one, on record before it
    /// starts.
    async fn start(
        &self,
        run: &Run,
        terminal: Option<&Terminal>,
        caller: &Caller,
        allowed: std::result::Result<(), Refused>,
    ) -> std::result::Result<Started, Refused> {
        let refused = |message: &str| Err(Refused::new(Why::Invalid, message));
        if !valid_id(&run.id) {
            return refused("a command's id is 1 to 64 letters, digits, '-', '_' or '.'");
        }
        let Some((program, arguments)) = run.command.split_first() else {
            return refused("there is no command");
        };
        if program.is_empty() {
            return refused("the command has no name");
        }
        let described = terminal.iter().flat_map(|terminal| &terminal.environment);
        if run
            .environment
            .iter()
            .chain(described)
            .any(|(name, value)| {
                name.is_empty() || name.contains(['=', '\0']) || value.contains('\0')
            })
        {
            return refused("a variable has a name or value that no system takes");
        }
        let (host, whose) = (self.clone(), caller.clone());
        let (id, name) = (run.id.clone(), program.clone());
        if let Err(why) = allowed {
            let refusal = why.clone();
            let recorded = blocking(move || {
                if host.refusals.admit() {
                    host.records.refuse(&whose, &id, &name, refusal)?;
                }
                Ok(())
            });
            if let Err(error) = recorded.await {
                switchy_log::warn!(error = %error, "remote.command.not_recorded");
            }
            return Err(why);
        }
        blocking(move || host.records.begin(&whose, &id, &name))
            .await
            .unwrap_or_else(|error| Err(no_record(&error)))?;
        let started = async {
            let mut guard = Guard::new(SHELL)?;
            let running = self.spawn(program, arguments, run, terminal).await?;
            guard
                .watch(running.group())
                .await
                .map_err(|error| unguarded(&error))?;
            Ok::<_, Refused>(Started { running, guard })
        };
        match started.await {
            Ok(started) => Ok(started),
            Err(refused) => {
                let (host, whose) = (self.clone(), caller.clone());
                let (id, why) = (run.id.clone(), refused.clone());
                if let Err(error) =
                    blocking(move || host.records.not_started(&whose, &id, why)).await
                {
                    switchy_log::warn!(error = %error, "remote.command.not_recorded");
                }
                Err(refused)
            }
        }
    }

    async fn spawn(
        &self,
        program: &str,
        arguments: &[String],
        run: &Run,
        terminal: Option<&Terminal>,
    ) -> std::result::Result<Running, Refused> {
        let directory = match (&self.home, &run.directory) {
            (Some(home), Some(directory)) => Some(home.join(directory)),
            (None, Some(directory)) => Some(PathBuf::from(directory)),
            (home, None) => home.clone(),
        };
        // Else a missing directory looks like a missing program.
        if directory.as_deref().is_some_and(|path| !is_directory(path)) {
            return Err(Refused::new(
                Why::NotStarted,
                "the host has no such directory",
            ));
        }
        let directory = directory.as_deref();
        let spawned = match terminal {
            Some(terminal) => {
                terminal::spawn(program, arguments, &run.environment, directory, terminal)
                    .await
                    .map(Running::Terminal)
            }
            None => on_pipes(program, arguments, run, directory).map(Running::Pipes),
        };
        spawned.map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Refused::new(Why::NoProgram, "the host has no such program"),
            _ => not_started(&error),
        })
    }

    /// Serve the streams of a command until it ended, then say how.
    async fn run(
        &self,
        started: Started,
        id: &str,
        caller: &Caller,
        read: FrameReader<impl AsyncRead + Unpin + Send>,
        mut write: impl switchy_async::io::AsyncWrite + Unpin + Send,
    ) -> Result<()> {
        let Started { running, guard } = started;
        let (frames, mut queued) = mpsc::channel::<Frame>(2);
        let (stop, mut stops) = mpsc::unbounded_channel::<Asked>();
        let (input, chunks) = mpsc::unbounded_channel();
        let lost = stop.clone();
        let (screen, shown) = match &running {
            Running::Pipes(_) => (None, None),
            Running::Terminal(process) => {
                let (screen, shown) = Screen::new(frames.clone(), process.control().size());
                (Some(screen), Some(shown))
            }
        };
        let writing = async move {
            let mut open = true;
            while let Some(frame) = queued.recv().await {
                // Without the stream, output is read on and dropped, so that
                // the command ends as it would have.
                if open && write_frame(&mut write, &frame).await.is_err() {
                    open = false;
                    let _ = lost.send(Asked::Lost);
                }
                // Whoever else could still send has nothing to say after it.
                if frame.kind == Kind::End {
                    break;
                }
            }
            if open {
                let _ = write.shutdown().await;
            }
        };
        let host = about(true, Some(caller.role));
        let (records, caller, id) = (Arc::clone(&self.records), caller.clone(), id.to_owned());
        let supervising = async move {
            frames
                .send(Frame::json(Kind::Answer, &Answer::Started(host))?)
                .await
                .map_err(io::Error::other)?;
            let (ending, stopped) = match (running, shown) {
                (Running::Terminal(process), Some(shown)) => {
                    terminal::serve(process, chunks, shown, &frames, &mut stops).await
                }
                (Running::Pipes(child), _) => piped(child, chunks, &frames, &mut stops).await,
                (Running::Terminal(_), None) => unreachable!("every terminal is shown"),
            };
            drop(guard);
            // First on record, then told: who is told can rely on the record.
            let recorded = blocking(move || records.end(&caller, &id, ending, stopped));
            if let Err(error) = recorded.await {
                switchy_log::warn!(error = %error, "remote.command.not_recorded");
            }
            let _ = frames.send(Frame::json(Kind::End, &ending)?).await;
            Ok::<_, io::Error>(())
        };
        let mut serving = pin!(async { switchy_async::join!(supervising, writing).0 });
        let mut listening = pin!(listen(read, input, screen, stop));
        let mut open = true;
        let served = loop {
            switchy_async::select! {
                served = &mut serving => break served,
                () = &mut listening, if open => open = false,
            }
        };
        // Whoever carries this stream gives up its output too once its input
        // finds nobody: so what still comes is read until the device closes.
        if open {
            let _ = time::timeout(LINGER, listening).await;
        }
        Ok(served?)
    }
}

/// Start a command with a pipe for each of its streams.
fn on_pipes(
    program: &str,
    arguments: &[String],
    run: &Run,
    directory: Option<&Path>,
) -> io::Result<Child> {
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(true)
        .kill_on_drop(true);
    for name in OWN_VARIABLES {
        command.env_remove(name);
    }
    command.envs(&run.environment);
    if let Some(directory) = directory {
        command.current_dir(directory);
    }
    command.spawn()
}

/// Carry the pipes of `child` until it ended.
async fn piped(
    mut child: Child,
    chunks: mpsc::UnboundedReceiver<Chunk>,
    frames: &mpsc::BoundedSender<Frame>,
    stops: &mut mpsc::UnboundedReceiver<Asked>,
) -> (Ending, Option<Stopped>) {
    let stdin = child.stdin.take();
    let mut feeding = pin!(async {
        feed(stdin, chunks, frames).await;
        std::future::pending::<()>().await;
    });
    let (output, errors) = (child.stdout.take(), child.stderr.take());
    let outputs = async {
        switchy_async::join!(
            pump(output, Kind::Output, frames),
            pump(errors, Kind::Error, frames)
        );
    };
    switchy_async::select! {
        end = supervise(&mut child, outputs, stops) => end,
        () = &mut feeding => unreachable!("feeding never ends"),
    }
}

async fn answered(
    write: &mut (impl switchy_async::io::AsyncWrite + Unpin),
    answer: &Answer,
) -> Result<()> {
    write_frame(write, &Frame::json(Kind::Answer, answer)?).await?;
    Ok(write.shutdown().await?)
}

/// Answer the one request on `stream` when there is no [`Host`], for `reason`.
pub async fn unavailable(stream: impl Duplex, reason: Refused) {
    if let Err(error) = refuse(stream, reason).await {
        switchy_log::debug!(error = %error, "remote.command.stream_ended");
    }
}

async fn refuse(stream: impl Duplex, reason: Refused) -> io::Result<()> {
    let (read, mut write) = super::halves::split(stream);
    let ask = time::timeout(ASK_TIMEOUT, FrameReader::new(read).read())
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    let answer = match ask.parse() {
        Ok(Ask::About) => Answer::About(about(false, None)),
        _ => Answer::Refused(reason),
    };
    write_frame(&mut write, &Frame::json(Kind::Answer, &answer)?).await?;
    write.shutdown().await
}

/// Nothing runs that could not be asked about later.
#[must_use]
pub fn no_record(error: &bmux_error::Error) -> Refused {
    Refused::new(
        Why::Unavailable,
        format!("the host can't keep its record of commands: {error:#}"),
    )
}

fn not_started(error: &io::Error) -> Refused {
    Refused::new(
        Why::NotStarted,
        format!("the host could not start the program: {error}"),
    )
}

/// Said apart from [`not_started`]: the command's own program is not at fault.
fn unguarded(error: &io::Error) -> Refused {
    Refused::new(
        Why::NotStarted,
        format!("the host could not start {SHELL}, which guards the command: {error}"),
    )
}

/// A command that runs.
struct Started {
    running: Running,
    guard: Guard,
}

enum Running {
    Pipes(Child),
    Terminal(PtyProcess),
}

impl Running {
    /// The process group it leads.
    fn group(&self) -> Option<u32> {
        match self {
            Self::Pipes(child) => child.id(),
            Self::Terminal(process) => Some(process.id()),
        }
    }
}

/// Ends a command's process group when this process is gone, however it went:
/// a killed one can't do that itself, and nobody would know the command later.
///
/// It is a shell that waits for its input to end, which only this process holds
/// open. Without process groups (Windows) there is none, and what a killed bmux
/// ran goes on.
struct Guard(Option<Child>);

/// Where every Unix has it: a service's `PATH` may name no directory with it.
const SHELL: &str = "/bin/sh";
/// Reads the group, then waits. Asked to end and after [`GRACE`] killed, as by a
/// lost connection; it stops looking as soon as nobody is left.
const GUARD: &str = r#"trap '' HUP INT TERM
PATH="$PATH:/usr/bin:/bin"
read -r group || exit 0
read -r _ && exit 0
kill -s TERM -- "-$group" || exit 0
for second in 1 2 3 4 5; do
    sleep 1
    kill -s 0 -- "-$group" || exit 0
done
kill -s KILL -- "-$group""#;

impl Guard {
    /// Started before the command, which never runs without it.
    fn new(shell: &str) -> std::result::Result<Self, Refused> {
        if !switchy_pty::behavior().process_groups {
            return Ok(Self(None));
        }
        // Of its own group, so that nothing meant for the command or for this
        // process reaches it.
        Command::new(shell)
            .args(["-c", GUARD])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(true)
            .spawn()
            .map(|guard| Self(Some(guard)))
            .map_err(|error| unguarded(&error))
    }

    async fn watch(&mut self, group: Option<u32>) -> io::Result<()> {
        if let Some(input) = self.0.as_mut().and_then(|guard| guard.stdin.as_mut())
            && let Some(group) = group
        {
            input.write_all(format!("{group}\n").as_bytes()).await?;
            input.flush().await?;
        }
        Ok(())
    }
}

impl Drop for Guard {
    /// The command ended, or is ended now. The guard goes before its input
    /// closes: it must not end what the command left running.
    fn drop(&mut self) {
        if let Some(guard) = &mut self.0 {
            let _ = guard.start_kill();
        }
    }
}

/// Why a command is to end.
pub(super) enum Asked {
    Stop(Stop),
    /// The device is gone.
    Lost,
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    rt::spawn_blocking_named("remote-command-record", work)
        .await
        .map_err(|error| bmux_error::err!("{error}"))?
}

fn is_directory(path: &Path) -> bool {
    switchy_fs::sync::metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// This machine, for a caller that `may_run` commands, as what it is now.
#[must_use]
pub fn about(may_run: bool, role: Option<Role>) -> About {
    About {
        system: std::env::consts::OS.to_owned(),
        processor: std::env::consts::ARCH.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        may_run,
        terminal: true,
        role: role.map(|role| role.name().to_owned()),
    }
}

/// Take what the device sends until it is gone. Never waits for the command:
/// the device may send no more input than was credited.
async fn listen(
    mut read: FrameReader<impl AsyncRead + Unpin>,
    input: mpsc::UnboundedSender<Chunk>,
    screen: Option<Screen>,
    stop: mpsc::UnboundedSender<Asked>,
) {
    let mut input = Some(input);
    let window = Arc::new(Semaphore::new(INPUT_WINDOW));
    loop {
        let Ok(frame) = read.read().await else {
            break;
        };
        match frame.kind {
            // One without bytes would cost the device no credit.
            Kind::Input if !frame.payload.is_empty() => {
                let Some(chunk) = Chunk::take(frame.payload, &window) else {
                    break;
                };
                match &input {
                    // Nobody takes it once the command ended.
                    Some(input) => drop(input.send(chunk)),
                    None => break,
                }
            }
            Kind::InputEnd => input = None,
            Kind::Stop => match frame.parse() {
                Ok(asked) => drop(stop.send(Asked::Stop(asked))),
                Err(_) => break,
            },
            _ if screen.as_ref().is_some_and(|screen| screen.take(&frame)) => {}
            _ => break,
        }
    }
    let _ = stop.send(Asked::Lost);
}

/// Input on its way to the command, counted against the device's credit.
pub(super) struct Chunk {
    bytes: Vec<u8>,
    window: Arc<Semaphore>,
}

impl Chunk {
    /// `None` when the device sent more than it may.
    fn take(bytes: Vec<u8>, window: &Arc<Semaphore>) -> Option<Self> {
        let length = u32::try_from(bytes.len()).ok()?;
        window.try_acquire_many(length).ok()?.forget();
        Some(Self {
            bytes,
            window: Arc::clone(window),
        })
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Welcome as much again: how much credit to send.
    pub(super) fn credited(self) -> usize {
        self.window.add_permits(self.bytes.len());
        self.bytes.len()
    }
}

/// Give the command its input. What it does not take, because it closed its
/// input or ended, is dropped as a pipe would.
async fn feed(
    mut stdin: Option<rt::process::ChildStdin>,
    mut chunks: mpsc::UnboundedReceiver<Chunk>,
    frames: &mpsc::BoundedSender<Frame>,
) {
    while let Some(chunk) = chunks.recv().await {
        if let Some(pipe) = &mut stdin {
            let written = async {
                pipe.write_all(&chunk.bytes).await?;
                pipe.flush().await
            };
            if written.await.is_err() {
                stdin = None;
            }
        }
        if frames.send(Frame::credit(chunk.credited())).await.is_err() {
            return;
        }
    }
    if let Some(mut pipe) = stdin {
        let _ = pipe.shutdown().await;
    }
}

/// Send what `pipe` gives until all who hold its other end closed it.
async fn pump(
    pipe: Option<impl AsyncRead + Unpin>,
    kind: Kind,
    frames: &mpsc::BoundedSender<Frame>,
) {
    let Some(mut pipe) = pipe else {
        return;
    };
    let mut buffer = vec![0; MAX_DATA];
    while let Ok(read @ 1..) = pipe.read(&mut buffer).await {
        if frames
            .send(Frame::new(kind, buffer[..read].to_vec()))
            .await
            .is_err()
        {
            return;
        }
    }
}

/// The first process of a command and the group it leads.
pub(super) trait Leader {
    /// What tells it that the device is gone.
    const LOST: Signal = Signal::Terminate;

    fn signal_group(&mut self, signal: Signal) -> io::Result<()>;
    fn wait(&mut self) -> impl Future<Output = io::Result<Ending>> + Send;
    /// Then end what is left of the group.
    fn wait_ending_group(&mut self) -> impl Future<Output = io::Result<Ending>> + Send;
}

impl Leader for Child {
    fn signal_group(&mut self, signal: Signal) -> io::Result<()> {
        Self::signal_group(self, signal)
    }
    async fn wait(&mut self) -> io::Result<Ending> {
        Self::wait(self).await.map(ending)
    }
    async fn wait_ending_group(&mut self) -> io::Result<Ending> {
        Self::wait_ending_group(self).await.map(ending)
    }
}

/// Wait until `child` and its `outputs` ended, or end them when asked to.
///
/// The child is not waited for while something may still have to be signalled:
/// until then its group's number is its own.
pub(super) async fn supervise(
    child: &mut impl Leader,
    outputs: impl Future<Output = ()>,
    stops: &mut mpsc::UnboundedReceiver<Asked>,
) -> (Ending, Option<Stopped>) {
    // Else its record would say that it runs.
    let known = |ending: io::Result<Ending>| {
        ending.unwrap_or_else(|error| {
            switchy_log::warn!(error = %error, "remote.command.ending_unknown");
            Ending::Unknown
        })
    };
    let mut outputs = pin!(outputs);
    let mut drained = false;
    let asked = loop {
        if drained {
            switchy_async::select! {
                status = child.wait() => return (known(status), None),
                Some(asked) = stops.recv() => break asked,
            }
        }
        switchy_async::select! {
            () = &mut outputs => drained = true,
            Some(asked) = stops.recv() => break asked,
        }
    };
    let stopped = match asked {
        Asked::Lost => Stopped::ConnectionLost,
        Asked::Stop(_) => Stopped::Asked,
    };
    let status = stop(child, outputs, drained, asked, stops).await;
    (known(status), Some(stopped))
}

/// A signal that is refused says nothing about the command: macOS refuses one
/// for a group whose processes all ended. So it is waited for all the same.
async fn stop<L: Leader>(
    child: &mut L,
    mut outputs: Pin<&mut impl Future<Output = ()>>,
    mut drained: bool,
    asked: Asked,
    stops: &mut mpsc::UnboundedReceiver<Asked>,
) -> io::Result<Ending> {
    let mut signal = signal_of::<L>(&asked);
    let deadline = time::Instant::now() + GRACE;
    while signal != Signal::Kill {
        if let Err(error) = child.signal_group(signal) {
            switchy_log::debug!(error = %error, "remote.command.not_signalled");
        }
        signal = loop {
            // All who held the output are gone: most often everything.
            if drained {
                switchy_async::select! {
                    status = child.wait_ending_group() => return status,
                    () = time::sleep_until(deadline) => break Signal::Kill,
                    Some(asked) = stops.recv() => if !matches!(asked, Asked::Lost) {
                        break signal_of::<L>(&asked);
                    },
                }
            } else {
                switchy_async::select! {
                    () = &mut outputs => drained = true,
                    () = time::sleep_until(deadline) => break Signal::Kill,
                    Some(asked) = stops.recv() => if !matches!(asked, Asked::Lost) {
                        break signal_of::<L>(&asked);
                    },
                }
            }
        };
    }
    let killed = child.signal_group(Signal::Kill);
    if !drained {
        let _ = time::timeout(DRAIN, outputs).await;
    }
    match killed {
        Ok(()) => child.wait().await,
        // It ended, or it is another user's now and can't be ended.
        Err(error) => time::timeout(DRAIN, child.wait())
            .await
            .unwrap_or(Err(error)),
    }
}

const fn signal_of<L: Leader>(asked: &Asked) -> Signal {
    match asked {
        Asked::Lost => L::LOST,
        Asked::Stop(Stop::Terminate) => Signal::Terminate,
        Asked::Stop(Stop::Interrupt) => Signal::Interrupt,
        Asked::Stop(Stop::Hangup) => Signal::Hangup,
        Asked::Stop(Stop::Kill) => Signal::Kill,
    }
}

#[cfg(any(unix, feature = "simulator"))]
fn ending(status: ExitStatus) -> Ending {
    use switchy_process::unix::ExitStatusExt as _;

    match (status.code(), status.signal()) {
        (Some(code), _) => Ending::Exited { code },
        (None, Some(signal)) => Ending::Signalled { signal },
        (None, None) => Ending::Unknown,
    }
}

#[cfg(not(any(unix, feature = "simulator")))]
fn ending(status: ExitStatus) -> Ending {
    status
        .code()
        .map_or(Ending::Unknown, |code| Ending::Exited { code })
}

#[cfg(all(test, unix, not(feature = "simulator")))]
mod tests {
    use super::*;
    use bmux_plugin_runtime::background::BackgroundTasks;
    use bmux_plugin_runtime::rt::io::HostIo;
    use std::os::unix::process::ExitStatusExt as _;

    fn refused() -> io::Error {
        io::ErrorKind::PermissionDenied.into()
    }

    /// A group macOS refuses to signal: every process of it ended, or (`None`)
    /// it is another user's.
    struct Refusing(Option<Ending>);

    impl Leader for Refusing {
        fn signal_group(&mut self, _signal: Signal) -> io::Result<()> {
            Err(refused())
        }
        async fn wait(&mut self) -> io::Result<Ending> {
            match self.0 {
                Some(status) => Ok(status),
                None => std::future::pending().await,
            }
        }
        async fn wait_ending_group(&mut self) -> io::Result<Ending> {
            self.wait().await
        }
    }

    #[switchy_async::test]
    async fn a_refused_signal_loses_no_status() {
        for asked in [Stop::Terminate, Stop::Kill] {
            let (stop, mut stops) = mpsc::unbounded_channel();
            stop.send(Asked::Stop(asked)).unwrap();
            let mut child = Refusing(Some(ending(ExitStatus::from_raw(15))));
            // Its output ends a moment later, as pipes of the dead do.
            let outputs = time::sleep(Duration::from_millis(20));
            assert_eq!(
                supervise(&mut child, outputs, &mut stops).await,
                (Ending::Signalled { signal: 15 }, Some(Stopped::Asked))
            );
        }
        // Nobody can end this one, and it holds nobody up.
        let (stop, mut stops) = mpsc::unbounded_channel();
        stop.send(Asked::Stop(Stop::Kill)).unwrap();
        let outputs = std::future::pending();
        assert_eq!(
            supervise(&mut Refusing(None), outputs, &mut stops).await,
            (Ending::Unknown, Some(Stopped::Asked))
        );
    }

    /// A command that does nothing, guarded, and what tells that it ended.
    async fn guarded(script: &str) -> (Child, Guard) {
        let mut guard = Guard::new(SHELL).unwrap();
        let child = Command::new("sh")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .process_group(true)
            .spawn()
            .unwrap();
        guard.watch(child.id()).await.unwrap();
        (child, guard)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_guard_is_not_a_missing_program() {
        BackgroundTasks::new()
            .with_host_io(std::iter::once(&HostIo::Process).collect())
            .scoped(async {
                let refused = Guard::new("/nowhere/sh").err().unwrap();
                assert_eq!(refused.why, Why::NotStarted);
                assert!(refused.message.contains("guards"), "{refused}");
            })
            .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_guard_ends_what_a_killed_bmux_left() {
        BackgroundTasks::new()
            .with_host_io(std::iter::once(&HostIo::Process).collect())
            .scoped(async {
                // As its input ends when the process that holds it is killed.
                let (mut child, mut guard) = guarded("sleep 60 & sleep 60").await;
                let mut output = child.stdout.take().unwrap();
                drop(guard.0.as_mut().unwrap().stdin.take());
                assert_eq!(output.read(&mut [0; 8]).await.unwrap(), 0, "all ended");
                assert_eq!(child.wait().await.unwrap().signal(), Some(15));

                // One that is dismissed ends nothing.
                let (mut child, guard) = guarded("exec sleep 60").await;
                drop(guard);
                let waited = time::timeout(Duration::from_millis(500), child.wait());
                assert!(waited.await.is_err(), "the command was ended");
                child.kill().await.unwrap();
            })
            .await;
    }
}
