//! Runs scripts with the system's shell: install scripts apart from everything, to their end and
//! that of everything they started, and those that a person asks for in the foreground.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::npmrc::Environment;

/// How long a script may take to end after the first Ctrl-C.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// How often it is looked at.
const PAUSE: Duration = Duration::from_millis(20);
/// The most of a line that is told at once.
const LONGEST_LINE: u64 = 8192;

/// Hears what scripts print: the package and a line, which may hold control characters.
pub type Say = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub struct Script<'a> {
    pub label: &'a str,
    /// For the system's shell.
    pub command: &'a OsStr,
    pub directory: &'a Path,
    /// All of it.
    pub environment: &'a Environment,
}

/// How a script ended.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Well,
    /// Why not.
    Badly(String),
    Interrupted,
}

/// Runs `script` without input or terminal. It holds `lock` as long as it runs, even if this
/// process is killed. When it ends, what it left running ends too. The first time `interrupted` is
/// set it is asked to end, then it is made to; the flag is set at the end if it was.
pub fn run(script: &Script<'_>, lock: &File, interrupted: &AtomicBool, say: &Say) -> End {
    let mut command = shell(script);
    command
        .current_dir(script.directory)
        .env_clear()
        .envs(script.environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match group::spawn(&mut command, lock) {
        Ok((child, group)) => wait(child, &group, script.label, interrupted, say),
        Err(error) => End::Badly(format!("cannot be started: {error}")),
    }
}

fn shell(script: &Script<'_>) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        /// No window, and none of ours.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut variables = script.environment.iter();
        let root = variables
            .find(|(name, _)| name.eq_ignore_ascii_case("SystemRoot"))
            .map(|(_, root)| root.into());
        let mut command = shell_for(script.command, root);
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    shell_for(script.command)
}

/// The shell that npm has, but not looked for in `PATH`: a package could have a command of that
/// name. `root` is the directory of Windows.
#[cfg(windows)]
fn shell_for(script: &OsStr, root: Option<std::ffi::OsString>) -> Command {
    use std::os::windows::process::CommandExt as _;
    let root = root.unwrap_or_else(|| "C:\\Windows".into());
    let mut command = Command::new(Path::new(&root).join("System32").join("cmd.exe"));
    let mut line = std::ffi::OsString::from("/d /s /c \"");
    line.push(script);
    line.push("\"");
    command.raw_arg(line);
    command
}

/// The shell that npm has, but not looked for in `PATH`: a package could have a command of that
/// name.
#[cfg(not(windows))]
fn shell_for(script: &OsStr) -> Command {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(script);
    command
}

/// The shell for a `script` in the foreground.
#[must_use]
pub fn shell_in_foreground(script: &OsStr) -> Command {
    #[cfg(windows)]
    return shell_for(script, std::env::var_os("SystemRoot"));
    #[cfg(not(windows))]
    shell_for(script)
}

/// Puts this process into the job called `name`, and with it all that it starts from now on.
///
/// # Errors
///
/// * There is no such job, or it is somebody else's.
#[cfg(windows)]
pub fn join_job(name: &OsStr) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, OpenJobObjectW};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    /// `JOB_OBJECT_ASSIGN_PROCESS`
    const ASSIGN: u32 = 1;
    let name: Vec<u16> = name.encode_wide().chain([0]).collect();
    // SAFETY: the name ends with a zero and lives until the call is over.
    let job = unsafe { OpenJobObjectW(ASSIGN, 0, name.as_ptr()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle is new, and nothing else owns it.
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    // SAFETY: the handle is open, and that of this process always is.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// How a program in the foreground ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    /// The number of the signal that ended it.
    Signal(i32),
}

/// Ctrl-C.
const INTERRUPT: i32 = 2;

/// Runs one program after the other with the terminal and the streams of this one, in the same
/// group of processes. It hears of the signals that come to this process.
#[derive(Clone, Default)]
pub struct Foreground(Arc<Mutex<Current>>);

#[derive(Default)]
struct Current {
    /// The number of the program that runs. It is taken away before the system can give the number
    /// to another one.
    program: Option<u32>,
    /// A signal after which nothing more is started.
    ended_by: Option<i32>,
}

impl Foreground {
    fn current(&self) -> MutexGuard<'_, Current> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Passes the signal `number` on, which came to this process, unless the program got it, too:
    /// the terminal sends Ctrl-C to all.
    pub fn pass_on(&self, number: i32) {
        let mut current = self.current();
        if current.program.is_none() || number != INTERRUPT {
            current.ended_by = Some(number);
        }
        #[cfg(unix)]
        if let Some(program) = current.program
            && !(number == INTERRUPT && has_terminal())
        {
            send(program, number);
        }
    }

    /// Runs `command` to its end.
    ///
    /// # Errors
    ///
    /// * It cannot be started.
    pub fn run(&self, command: &mut Command) -> io::Result<Exit> {
        let mut current = self.current();
        if let Some(number) = current.ended_by {
            return Ok(Exit::Signal(number));
        }
        // A signal that comes meanwhile waits for the lock.
        let mut child = command.spawn()?;
        current.program = Some(child.id());
        drop(current);
        #[cfg(unix)]
        wait_for_end(&child);
        #[cfg(not(unix))]
        let status = child.wait();
        let mut current = self.current();
        #[cfg(unix)]
        let status = child.wait();
        current.program = None;
        let ended_by = current.ended_by;
        drop(current);
        let exit = exit_of(status?);
        Ok(match (exit, ended_by) {
            // It ended well, but what follows was not to start.
            (Exit::Code(0), Some(number)) => Exit::Signal(number),
            _ => exit,
        })
    }
}

fn exit_of(status: ExitStatus) -> Exit {
    #[cfg(unix)]
    if let Some(number) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return Exit::Signal(number);
    }
    Exit::Code(status.code().unwrap_or(1))
}

/// Waits until `child` ended, but leaves its number taken.
#[cfg(unix)]
fn wait_for_end(child: &Child) {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let id = WaitId::Pid(Pid::from_child(child));
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    while waitid(id.clone(), options).is_err_and(|error| error == rustix::io::Errno::INTR) {}
}

/// Whether this process is in the group that the terminal sends Ctrl-C to.
#[cfg(unix)]
fn has_terminal() -> bool {
    File::open("/dev/tty").is_ok_and(|terminal| {
        rustix::termios::tcgetpgrp(terminal) == Ok(rustix::process::getpgrp())
    })
}

#[cfg(unix)]
fn send(program: u32, number: i32) {
    use rustix::process::{Pid, Signal, kill_process};
    let program = i32::try_from(program).ok().and_then(Pid::from_raw);
    if let (Some(program), Some(signal)) = (program, Signal::from_named_raw(number)) {
        let _ = kill_process(program, signal);
    }
}

fn wait(
    mut child: Child,
    group: &group::Group,
    label: &str,
    interrupted: &AtomicBool,
    say: &Say,
) -> End {
    let (sender, readers) = mpsc::channel::<()>();
    let hears = Arc::new(AtomicBool::new(true));
    let outputs: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|output| Box::new(output) as _),
        child.stderr.take().map(|output| Box::new(output) as _),
    ];
    for output in outputs.into_iter().flatten() {
        let (say, label, hears) = (Arc::clone(say), label.to_string(), Arc::clone(&hears));
        let sender = sender.clone();
        // Without a thread its output is not told; that is no reason to stop.
        let _ = std::thread::Builder::new()
            .name("bmux-js-install-script".to_string())
            .spawn(move || {
                tell(output, &label, &say, &hears);
                drop(sender);
            });
    }
    drop(sender);
    let mut until: Option<Instant> = None;
    while !group.has_ended(&mut child) {
        if interrupted.swap(false, Ordering::Relaxed) {
            if until.is_some() {
                group.kill();
            } else {
                group.interrupt();
                until = Some(Instant::now() + PATIENCE);
            }
        }
        if until.is_some_and(|until| Instant::now() >= until) {
            group.kill();
        }
        std::thread::sleep(PAUSE);
    }
    group.kill();
    let status = child.wait();
    // Both pipes end now, unless something left the group and holds them.
    let _ = readers.recv_timeout(Duration::from_secs(1));
    hears.store(false, Ordering::Relaxed);
    if until.is_some() || interrupted.load(Ordering::Relaxed) {
        interrupted.store(true, Ordering::Relaxed);
        return End::Interrupted;
    }
    match status {
        Ok(status) if status.success() => End::Well,
        Ok(status) => End::Badly(format!("failed ({})", shown(status))),
        Err(error) => End::Badly(format!("cannot be waited for: {error}")),
    }
}

fn shown(status: ExitStatus) -> String {
    let code = status.code();
    code.map_or_else(|| status.to_string(), |code| format!("exit code {code}"))
}

fn tell(output: impl Read, label: &str, say: &Say, hears: &AtomicBool) {
    let mut output = BufReader::new(output);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = output
            .by_ref()
            .take(LONGEST_LINE)
            .read_until(b'\n', &mut line);
        if matches!(read, Ok(0) | Err(_)) || !hears.load(Ordering::Relaxed) {
            return;
        }
        let text = String::from_utf8_lossy(&line);
        say(label, text.trim_end_matches(['\n', '\r']));
    }
}

/// A session of its own: it has no terminal, and one signal reaches all of it.
#[cfg(unix)]
mod group {
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd as _, BorrowedFd};
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, Command};

    use rustix::io::FdFlags;
    use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};

    pub struct Group(Pid);

    pub fn spawn(command: &mut Command, lock: &File) -> io::Result<(Child, Group)> {
        let lock = lock.as_raw_fd();
        // SAFETY: both are system calls that may be made between fork and exec, and nothing is
        // allocated. `lock` is open in the child, which is a copy of this process, and the caller
        // borrows the file until `spawn` returns.
        unsafe {
            command.pre_exec(move || {
                rustix::process::setsid()?;
                let lock = BorrowedFd::borrow_raw(lock);
                rustix::io::fcntl_setfd(lock, FdFlags::empty())?;
                Ok(())
            });
        }
        let child = command.spawn()?;
        let group = Group(Pid::from_child(&child));
        Ok((child, group))
    }

    impl Group {
        /// The first process is not waited for yet, so its number, which is the group's, is not
        /// given to another one.
        pub fn has_ended(&self, _: &mut Child) -> bool {
            let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
            match waitid(WaitId::Pid(self.0), options) {
                Ok(status) => status.is_some(),
                Err(error) => error != rustix::io::Errno::INTR,
            }
        }

        pub fn interrupt(&self) {
            let _ = kill_process_group(self.0, Signal::INT);
        }

        pub fn kill(&self) {
            let _ = kill_process_group(self.0, Signal::KILL);
        }
    }
}

/// A job object: what is in it ends with it, also when this process is killed.
#[cfg(windows)]
mod group {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::process::{Child, Command};
    use std::ptr::null;

    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    pub struct Group(OwnedHandle);

    pub fn spawn(command: &mut Command, _: &File) -> io::Result<(Child, Group)> {
        let job = create()?;
        let mut child = command.spawn()?;
        // A program that the shell started before this would be outside of the job. It takes the
        // shell far longer to start than this call.
        // SAFETY: both handles are open.
        let assigned =
            unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
        if assigned == 0 {
            let error = io::Error::last_os_error();
            // One that ended already needs no job.
            if child.try_wait()?.is_none() {
                child.kill()?;
                child.wait()?;
                return Err(error);
            }
        }
        Ok((child, Group(job)))
    }

    fn create() -> io::Result<OwnedHandle> {
        // SAFETY: no attributes and no name are given, which is allowed.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle is new, and nothing else owns it.
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = u32::try_from(size_of_val(&limits)).map_err(io::Error::other)?;
        // SAFETY: `limits` is what this kind of information needs, with its size.
        let set = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size,
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    impl Group {
        /// The shell; what it left running is ended after it.
        #[allow(
            clippy::unused_self,
            reason = "the group is what is asked on other systems"
        )]
        pub fn has_ended(&self, child: &mut Child) -> bool {
            !matches!(child.try_wait(), Ok(None))
        }

        /// It has no console in which Ctrl-C could be pressed.
        pub fn interrupt(&self) {
            self.kill();
        }

        pub fn kill(&self) {
            // SAFETY: the handle is open.
            unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{End, Say, Script, group, run, shell};
    use crate::testing::{Directory, runs};
    use std::collections::BTreeMap;
    use std::fs::{self, File};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// Runs `command` in a directory with a `lock`, and sets the flag each time it says "ready".
    fn run_in(directory: &Directory, command: &str) -> (End, Vec<String>) {
        let interrupted = Arc::new(AtomicBool::new(false));
        let lines = Arc::new(Mutex::new(Vec::new()));
        let (heard, flag) = (Arc::clone(&lines), Arc::clone(&interrupted));
        let say: Say = Arc::new(move |label, line| {
            if line == "ready" {
                flag.store(true, Ordering::Relaxed);
            } else {
                heard.lock().unwrap().push(format!("{label}|{line}"));
            }
        });
        let lock = File::create(directory.path("lock")).unwrap();
        lock.lock().unwrap();
        let path = std::env::var("PATH").unwrap();
        let script = Script {
            label: "p@1",
            command: command.as_ref(),
            directory: &directory.path(""),
            environment: &BTreeMap::from([("PATH".to_string(), path)]),
        };
        let end = run(&script, &lock, &interrupted, &say);
        assert_eq!(interrupted.load(Ordering::Relaxed), end == End::Interrupted);
        let mut lines = lines.lock().unwrap().clone();
        lines.sort();
        (end, lines)
    }

    #[test]
    fn output_and_ends_are_told() {
        let directory = Directory::new();
        let command = "echo a; echo b >&2; read x || printf 'no input'";
        let (end, lines) = run_in(&directory, command);
        assert_eq!(end, End::Well);
        assert_eq!(lines, ["p@1|a", "p@1|b", "p@1|no input"]);
        let (end, _) = run_in(&directory, "exit 3");
        assert_eq!(end, End::Badly("failed (exit code 3)".to_string()));
        let (end, _) = run_in(&directory, "kill -9 $$");
        assert!(
            matches!(&end, End::Badly(why) if why.contains("signal")),
            "{end:?}"
        );
        // No terminal, which it could wait at.
        let (end, _) = run_in(&directory, "! (: < /dev/tty) 2>/dev/null");
        assert_eq!(end, End::Well);
    }

    #[test]
    fn what_a_script_leaves_running_ends_with_it() {
        let directory = Directory::new();
        let begin = Instant::now();
        let (end, _) = run_in(&directory, "sleep 60 & echo $! > pid");
        assert_eq!(end, End::Well);
        assert!(begin.elapsed() < Duration::from_secs(30));
        let pid = fs::read_to_string(directory.path("pid")).unwrap();
        let begin = Instant::now();
        while runs(pid.trim()) {
            assert!(begin.elapsed() < Duration::from_secs(30), "it still runs");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn an_interruption_asks_and_then_insists() {
        let directory = Directory::new();
        let polite = "trap 'echo asked; exit 0' INT; echo ready; while :; do sleep 0.1; done";
        let (end, lines) = run_in(&directory, polite);
        assert_eq!(end, End::Interrupted);
        assert_eq!(lines, ["p@1|asked"]);
        // One that does not listen: after a while, or at once if it is pressed again.
        let deaf = "trap '' INT; echo ready; while :; do sleep 0.1; done";
        assert_eq!(run_in(&directory, deaf).0, End::Interrupted);
        let deaf = "trap 'echo ready' INT; echo ready; while :; do sleep 0.1; done";
        assert_eq!(run_in(&directory, deaf).0, End::Interrupted);
    }

    /// As if this process were killed: its own handle is closed while the script runs.
    #[test]
    fn a_script_holds_the_lock() {
        let directory = Directory::new();
        let path = directory.path("lock");
        let lock = File::create(&path).unwrap();
        lock.lock().unwrap();
        let is_free = || File::open(&path).unwrap().try_lock().is_ok();
        // The shell ends at once, and what it started goes on.
        let mut command = shell(&Script {
            label: "p@1",
            command: "sleep 60 &".as_ref(),
            directory: &directory.path(""),
            environment: &BTreeMap::new(),
        });
        let (mut child, group) = group::spawn(&mut command, &lock).unwrap();
        drop(lock);
        assert!(child.wait().unwrap().success());
        assert!(!is_free());
        group.kill();
        let begin = Instant::now();
        while !is_free() {
            assert!(begin.elapsed() < Duration::from_secs(30), "still locked");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
