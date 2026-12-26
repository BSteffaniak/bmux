//! The pane process of a playbook's program: a private mode of the bmux
//! executable that gives the engine a real terminal.
//!
//! It holds no program. It owns the pane's pseudo terminal, tells the engine
//! of input, sizes and signals, and writes, signals itself or ends as told.
//! So bmux carries little more than this file, and pays one comparison of its
//! first argument at start.

use std::ffi::OsString;

/// The first argument that selects this mode; the engine's socket follows.
pub const PROGRAM_MODE: &str = "__playbook-program";

/// Run as a program's pane process if `arguments` (after the program's name)
/// ask for it. It returns only when it could not, or when the engine is gone.
///
/// # Errors
/// The terminal or the engine cannot be reached.
pub fn try_run(
    mut arguments: impl Iterator<Item = OsString>,
) -> Option<bmux_error::Result<std::convert::Infallible>> {
    if arguments.next()? != PROGRAM_MODE {
        return None;
    }
    let socket = arguments.next()?;
    Some(imp::run(&socket))
}

#[cfg(not(unix))]
mod imp {
    pub(super) fn run(_socket: &std::ffi::OsStr) -> bmux_error::Result<std::convert::Infallible> {
        bmux_error::bail!("playbook programs need a Unix host")
    }
}

#[cfg(unix)]
mod imp {
    use std::io::{self, Read as _, Write as _};
    use std::os::fd::{AsRawFd as _, IntoRawFd as _};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};

    use bmux_error::{Context as _, Result};

    use crate::program::wire::{FromPane, MAX_BYTES, ToPane};

    /// The signals told to the engine; what they do is the program's choice.
    const SIGNALS: [libc::c_int; 7] = [
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGTERM,
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGWINCH,
    ];

    /// Where the signal handler writes the number of a signal that came in.
    static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn on_signal(signal: libc::c_int) {
        let number = u8::try_from(signal).unwrap_or(0);
        // SAFETY: write is async-signal-safe, and the descriptor stays open for
        // the life of the process.
        unsafe {
            libc::write(
                SIGNAL_PIPE.load(Ordering::SeqCst),
                (&raw const number).cast(),
                1,
            )
        };
    }

    fn set_action(signal: libc::c_int, handler: libc::sighandler_t) -> io::Result<()> {
        // SAFETY: a zeroed sigaction is a valid starting value.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = handler;
        action.sa_flags = libc::SA_RESTART;
        // SAFETY: valid pointers; the handler is async-signal-safe.
        let result = unsafe {
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(signal, &raw const action, std::ptr::null_mut())
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// The engine's side of the socket. Sizes and input go through one lock, so
    /// that a size is always told before input that was read after it.
    struct Engine {
        stream: UnixStream,
        size: (u16, u16),
    }

    impl Engine {
        fn send(&mut self, message: &FromPane) -> io::Result<()> {
            self.stream.write_all(&message.encode())
        }

        fn tell_size(&mut self) -> io::Result<()> {
            let size = terminal_size()?;
            if size != self.size {
                self.size = size;
                let (cols, rows) = size;
                self.send(&FromPane::Size { cols, rows })?;
            }
            Ok(())
        }
    }

    fn terminal_size() -> io::Result<(u16, u16)> {
        let size = bmux_terminal::terminal::window_size()?;
        Ok((size.columns, size.rows))
    }

    pub(super) fn run(socket: &std::ffi::OsStr) -> Result<std::convert::Infallible> {
        let (mut signals, handler_end) = UnixStream::pair()?;
        // The handler must never block; a full pipe holds signals enough.
        handler_end.set_nonblocking(true)?;
        SIGNAL_PIPE.store(handler_end.into_raw_fd(), Ordering::SeqCst);
        for signal in SIGNALS {
            set_action(signal, on_signal as *const () as libc::sighandler_t)?;
        }
        bmux_terminal::terminal::enable_raw_mode().context("the program has no terminal")?;

        let mut commands =
            UnixStream::connect(socket).context("the playbook of this program is gone")?;
        let (cols, rows) = terminal_size()?;
        let mut engine = Engine {
            stream: commands.try_clone()?,
            size: (cols, rows),
        };
        engine.send(&FromPane::Hello { cols, rows })?;
        let engine = Arc::new(Mutex::new(engine));

        let of_commands = Arc::clone(&engine);
        let of_signals = Arc::clone(&engine);
        std::thread::Builder::new()
            .name("program-signals".into())
            .spawn(move || {
                let mut number = [0];
                while signals.read_exact(&mut number).is_ok() {
                    let mut engine = lock(&of_signals);
                    let signal = libc::c_int::from(number[0]);
                    let told = if signal == libc::SIGWINCH {
                        engine.tell_size()
                    } else {
                        engine.send(&FromPane::Signal(signal))
                    };
                    if told.is_err() {
                        break;
                    }
                }
            })?;
        std::thread::Builder::new()
            .name("program-input".into())
            .spawn(move || {
                let mut input = io::stdin().lock();
                let mut buffer = vec![0; MAX_BYTES];
                loop {
                    match input.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => {
                            let mut engine = lock(&engine);
                            if engine.tell_size().is_err()
                                || engine
                                    .send(&FromPane::Input(buffer[..read].to_vec()))
                                    .is_err()
                            {
                                break;
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                // The terminal or the engine is gone, and nobody is left to serve.
                std::process::exit(1);
            })?;

        obey(&mut commands, &of_commands)
    }

    fn lock(engine: &Mutex<Engine>) -> std::sync::MutexGuard<'_, Engine> {
        engine.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn obey(commands: &mut UnixStream, engine: &Mutex<Engine>) -> Result<std::convert::Infallible> {
        let mut pending = Vec::new();
        let mut buffer = vec![0; MAX_BYTES];
        loop {
            while let Some(command) = ToPane::take(&mut pending).inspect_err(|error| {
                // The step that caused it can then say why the program is gone.
                let _ = lock(engine).send(&FromPane::Failed(error.to_string()));
            })? {
                match command {
                    ToPane::Write(bytes) => {
                        let mut output = io::stdout().lock();
                        output.write_all(&bytes)?;
                        output.flush()?;
                    }
                    ToPane::Raise(signal) => {
                        // SAFETY: signals only this process.
                        unsafe { libc::kill(libc::getpid(), signal) };
                    }
                    ToPane::Exit(code) => {
                        drain_output();
                        std::process::exit(code);
                    }
                    ToPane::EndBy(signal) => {
                        drain_output();
                        end_by(signal)?;
                    }
                    ToPane::Crash => end_by(libc::SIGSEGV)?,
                }
            }
            let read = commands.read(&mut buffer)?;
            if read == 0 {
                drain_output();
                bmux_error::bail!("the playbook of this program ended");
            }
            pending.extend_from_slice(&buffer[..read]);
        }
    }

    /// Wait until the terminal took what was written to it. Its modes stay as
    /// they are: nobody uses it after this process, and with its echo back on
    /// it would show input that still comes in.
    fn drain_output() {
        // SAFETY: waits for this process's own terminal.
        unsafe { libc::tcdrain(io::stdout().as_raw_fd()) };
    }

    /// End by `signal`, as if nothing handled it.
    fn end_by(signal: libc::c_int) -> Result<()> {
        // The end is on purpose; it leaves no core file.
        let limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a valid limit for this process only.
        unsafe { libc::setrlimit(libc::RLIMIT_CORE, &raw const limit) };
        set_action(signal, libc::SIG_DFL)?;
        // SAFETY: signals only this process.
        unsafe { libc::kill(libc::getpid(), signal) };
        // Another thread may take the signal; it ends them all.
        loop {
            std::thread::park();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_private_argument_selects_the_mode() {
        let run = |arguments: &[&str]| try_run(arguments.iter().map(OsString::from)).is_some();
        assert!(!run(&[]));
        assert!(!run(&["attach"]));
        assert!(!run(&["attach", PROGRAM_MODE]));
        // Without a socket it is left to ordinary parsing, which refuses it.
        assert!(!run(&[PROGRAM_MODE]));
    }
}
