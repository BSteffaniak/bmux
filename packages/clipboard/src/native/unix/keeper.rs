//! A small process that owns the copied text, so that it outlives the program that copied it.
//!
//! X11 and Wayland keep no copy of a selection: they ask its owner for it on every paste, and an
//! owner that exits takes the text along, unless a clipboard manager saved it. Like `wl-copy` and
//! `xclip`, a program that calls [`run_or_register`] first thing in `main` therefore hands each
//! copied text to a process of its own: this same executable, started in a private mode. The
//! process ends as soon as another program (or the next copy) takes the clipboard, or the display
//! goes away.
//!
//! The text travels through a pipe only: never through an argument, the environment or a file.
use super::{LIMIT, failure, wake, wayland, x11};
use crate::ClipboardError;
use std::{
    fs::File,
    io::{Read as _, Write as _},
    os::fd::AsRawFd,
    os::unix::process::CommandExt as _,
    path::PathBuf,
    process::{Child, ChildStdout, Command, Stdio},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// The private argument that makes the executable a keeper.
const MODE: &str = "__clipboard-keeper";
/// What a keeper answers once it owns the clipboard; anything else is why it does not.
const OWNED: &[u8] = b"owned";
/// Covers the bounded waits of both backends, so this only ends a keeper that hangs.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether this executable's `main` serves [`MODE`].
static REGISTERED: AtomicBool = AtomicBool::new(false);
/// Keepers started here, until they were seen to have ended (an ended child stays a zombie until
/// then).
static KEEPERS: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// Be a keeper when started as one, and return its exit code. Otherwise note that this executable
/// can be started as one.
pub fn run_or_register() -> Option<u8> {
    if std::env::args_os().nth(1).is_some_and(|mode| mode == MODE) {
        return Some(u8::from(!run()));
    }
    REGISTERED.store(true, Ordering::Relaxed);
    None
}

/// Give `text` to a new keeper and wait until it owns the clipboard. `None` when no keeper can
/// run, so the caller has to own the text itself.
pub fn keep(text: &[u8]) -> Option<Result<(), ClipboardError>> {
    // A display forwarded over SSH ends with the connection, which in turn waits for the
    // programs using it: a keeper would hold up the logout and gain nothing.
    if !REGISTERED.load(Ordering::Relaxed) || crate::ssh_session() {
        return None;
    }
    let mut child = match Command::new(executable()?)
        .arg0("bmux")
        .arg(MODE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            switchy_log::warn!(%error, "starting a clipboard keeper failed");
            return None;
        }
    };
    let answer = ask(&mut child, text);
    if matches!(answer, Ok(ref answer) if answer == OWNED) {
        let mut keepers = KEEPERS.lock().unwrap_or_else(PoisonError::into_inner);
        keepers.retain_mut(|keeper| matches!(keeper.try_wait(), Ok(None)));
        keepers.push(child);
        drop(keepers);
        return Some(Ok(()));
    }
    let _ = child.kill();
    let _ = child.wait();
    match answer {
        Ok(refusal) if !refusal.is_empty() => Some(Err(failure(
            "native-unix",
            String::from_utf8_lossy(&refusal).into_owned(),
        ))),
        // It ended without a word: this executable cannot be started as a keeper after all.
        Ok(_) => None,
        Err(error) => Some(Err(failure(
            "native-unix",
            format!("clipboard keeper: {error}"),
        ))),
    }
}

/// This very executable, also after an update replaced its file.
fn executable() -> Option<PathBuf> {
    let running = PathBuf::from("/proc/self/exe");
    if running.exists() {
        return Some(running);
    }
    std::env::current_exe().ok()
}

fn ask(child: &mut Child, text: &[u8]) -> std::io::Result<Vec<u8>> {
    // A keeper reads everything before it does anything else, so this does not wait for the
    // display. One that ended early breaks the pipe; what it answered says more.
    let _ = child.stdin.take().expect("piped stdin").write_all(text);
    let answer = child.stdout.take().expect("piped stdout");
    read_until(answer, Instant::now() + ANSWER_TIMEOUT)
}

fn read_until(mut answer: ChildStdout, deadline: Instant) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        let mut fds = [wake::polled(answer.as_raw_fd(), libc::POLLIN)];
        wake::wait(&mut fds, Some(deadline))?;
        if fds[0].revents == 0 {
            if Instant::now() >= deadline {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            continue;
        }
        match answer.read(&mut buffer)? {
            0 => return Ok(bytes),
            count => bytes.extend_from_slice(&buffer[..count]),
        }
    }
}

/// The keeper itself: read the text, own the clipboard with it, say so, and serve it until it is
/// replaced. Whether it owned the clipboard.
fn run() -> bool {
    // Leave the terminal's session, so neither its keys nor its end reach this process, and keep
    // no directory in use. Neither can fail in a way that matters.
    // SAFETY: plain system calls; the path is a NUL-terminated literal.
    unsafe {
        libc::setsid();
        libc::chdir(c"/".as_ptr());
    }
    let mut text = Vec::new();
    let limit = u64::try_from(LIMIT).unwrap_or(u64::MAX);
    let read = std::io::stdin()
        .lock()
        .take(limit + 1)
        .read_to_end(&mut text);
    let owner = match read {
        Ok(_) if text.len() > LIMIT => Err("clipboard text exceeds the transfer limit".into()),
        Ok(_) => Owner::acquire(text).map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    match owner {
        Ok(owner) => {
            answer(OWNED);
            owner.serve();
            true
        }
        Err(error) => {
            answer(error.as_bytes());
            false
        }
    }
}

/// Answer the program that copied, and let go of the pipes to it.
fn answer(message: &[u8]) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(message).and_then(|()| stdout.flush());
    if let Ok(null) = File::options().read(true).write(true).open("/dev/null") {
        for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO] {
            // SAFETY: replaces two standard descriptors by an open one.
            unsafe { libc::dup2(null.as_raw_fd(), fd) };
        }
    }
}

enum Owner {
    Wayland(Box<wayland::Keeper>),
    X11(Box<x11::Keeper>),
}

impl Owner {
    /// On the display an ordinary copy would go to (see [`super::write`]).
    fn acquire(text: Vec<u8>) -> Result<Self, ClipboardError> {
        let x11 = |text| x11::Keeper::acquire(text).map(|owner| Self::X11(Box::new(owner)));
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return x11(text);
        }
        let fallback = std::env::var_os("DISPLAY").map(|_| text.clone());
        match (wayland::Keeper::acquire(text), fallback) {
            (Ok(owner), _) => Ok(Self::Wayland(Box::new(owner))),
            (Err(error), None) => Err(error),
            (Err(wayland), Some(text)) => {
                x11(text).map_err(|x11| failure("native-unix", format!("{wayland}; {x11}")))
            }
        }
    }

    fn serve(self) {
        match self {
            Self::Wayland(owner) => owner.serve(),
            Self::X11(owner) => owner.serve(),
        }
    }
}
