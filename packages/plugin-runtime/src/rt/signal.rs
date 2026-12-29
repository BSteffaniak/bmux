//! Process signals and console control events on the host runtime, the same
//! API in both packaging modes.
//!
//! Bundled builds listen through Tokio's signal driver directly. Dynamic
//! builds hold a host object through the plug-rt table: the host registers the
//! listener on its own runtime and wakes the plugin task on each delivery.
//! Listening needs [`super::io::HostIo::Signal`] (`Declarations::host_io`);
//! undeclared use fails with [`std::io::ErrorKind::PermissionDenied`].
//!
//! Deliveries arriving while no one polls coalesce, as with Tokio: a
//! listener observes that at least one signal arrived, not how many.
//! [`ctrl_c`] waits for one interrupt.
use super::net::Route;
use super::remote_io::RemoteObject;
use serde::{Deserialize, Serialize};
use std::{
    fmt, io,
    task::{Context, Poll},
};

/// A signal (Unix) or console control event (Windows) a plugin can observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SignalKind {
    /// `SIGINT` on Unix; Ctrl-C on Windows.
    Interrupt,
    /// `SIGTERM` on Unix; Ctrl-Break on Windows.
    Terminate,
    /// `SIGHUP` on Unix; the console closing on Windows.
    Hangup,
    /// `SIGTSTP` (terminal stop). Unix only.
    Suspend,
    /// `SIGCONT`: the process goes on after it was stopped. Unix only.
    Continue,
    /// `SIGQUIT`. Unix only.
    Quit,
    /// `SIGWINCH`: the terminal has another size. Unix only.
    WindowChange,
    /// The user logging off. Windows only.
    Logoff,
    /// The system shutting down. Windows only.
    Shutdown,
}

fn unsupported(kind: SignalKind) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("signal {kind:?} is not delivered on this platform"),
    )
}

/// `SIGTSTP`, whose number differs between Unix families. Simulated signals have Linux's.
#[cfg(unix)]
const SIGTSTP: i32 = if cfg!(any(
    feature = "simulator",
    target_os = "linux",
    target_os = "android"
)) {
    20
} else {
    18
};

/// `SIGCONT`, likewise.
#[cfg(unix)]
const SIGCONT: i32 = if cfg!(any(
    feature = "simulator",
    target_os = "linux",
    target_os = "android"
)) {
    18
} else {
    19
};

/// A listener registered with this process's runtime (the bundled facade
/// and the host side of the boundary).
pub(crate) enum NativeSignal {
    #[cfg(unix)]
    Unix(switchy_async::signal::unix::Signal),
    #[cfg(windows)]
    CtrlC(switchy_async::signal::windows::CtrlC),
    #[cfg(windows)]
    CtrlBreak(switchy_async::signal::windows::CtrlBreak),
    #[cfg(windows)]
    CtrlClose(switchy_async::signal::windows::CtrlClose),
    #[cfg(windows)]
    CtrlLogoff(switchy_async::signal::windows::CtrlLogoff),
    #[cfg(windows)]
    CtrlShutdown(switchy_async::signal::windows::CtrlShutdown),
}

impl NativeSignal {
    /// Register a listener; must run inside the runtime.
    pub(crate) fn new(kind: SignalKind) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use switchy_async::signal::unix::{SignalKind as Unix, signal};
            let raw = match kind {
                SignalKind::Interrupt => Unix::interrupt(),
                SignalKind::Terminate => Unix::terminate(),
                SignalKind::Hangup => Unix::hangup(),
                SignalKind::Suspend => Unix::from_raw(SIGTSTP),
                SignalKind::Continue => Unix::from_raw(SIGCONT),
                SignalKind::Quit => Unix::quit(),
                SignalKind::WindowChange => Unix::window_change(),
                SignalKind::Logoff | SignalKind::Shutdown => return Err(unsupported(kind)),
            };
            Ok(Self::Unix(signal(raw)?))
        }
        #[cfg(windows)]
        {
            use switchy_async::signal::windows;
            Ok(match kind {
                SignalKind::Interrupt => Self::CtrlC(windows::ctrl_c()?),
                SignalKind::Terminate => Self::CtrlBreak(windows::ctrl_break()?),
                SignalKind::Hangup => Self::CtrlClose(windows::ctrl_close()?),
                SignalKind::Logoff => Self::CtrlLogoff(windows::ctrl_logoff()?),
                SignalKind::Shutdown => Self::CtrlShutdown(windows::ctrl_shutdown()?),
                SignalKind::Suspend
                | SignalKind::Continue
                | SignalKind::Quit
                | SignalKind::WindowChange => {
                    return Err(unsupported(kind));
                }
            })
        }
    }

    /// `Some` per delivery; `None` once the listener can no longer receive.
    pub(crate) fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<()>> {
        match self {
            #[cfg(unix)]
            Self::Unix(signal) => signal.poll_recv(cx),
            #[cfg(windows)]
            Self::CtrlC(signal) => signal.poll_recv(cx),
            #[cfg(windows)]
            Self::CtrlBreak(signal) => signal.poll_recv(cx),
            #[cfg(windows)]
            Self::CtrlClose(signal) => signal.poll_recv(cx),
            #[cfg(windows)]
            Self::CtrlLogoff(signal) => signal.poll_recv(cx),
            #[cfg(windows)]
            Self::CtrlShutdown(signal) => signal.poll_recv(cx),
        }
    }
}

enum Inner {
    #[cfg(not(bmux_plugin_dylib))]
    Local(NativeSignal),
    Remote(RemoteObject),
}

/// A listener for one [`SignalKind`], owned by the plugin scope that opened
/// it and released with it.
pub struct Signal {
    inner: Inner,
}

impl fmt::Debug for Signal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Signal").finish_non_exhaustive()
    }
}

impl Signal {
    /// Listen for `kind`. Needs [`super::io::HostIo::Signal`].
    ///
    /// # Errors
    /// Undeclared use, a kind this platform does not deliver, or the host
    /// could not register the listener.
    pub fn new(kind: SignalKind) -> io::Result<Self> {
        Self::new_via(Route::current()?, kind)
    }

    pub(crate) fn new_via(route: Route, kind: SignalKind) -> io::Result<Self> {
        let inner = match route {
            #[cfg(not(bmux_plugin_dylib))]
            Route::Local => {
                super::io::check_local(super::io::HostIo::Signal)?;
                Inner::Local(NativeSignal::new(kind)?)
            }
            Route::Remote { .. } => {
                Inner::Remote(route.open_now(&super::io::OpenRequest::Signal { kind })?)
            }
        };
        Ok(Self { inner })
    }

    /// Poll for the next delivery: `Some` per delivery, `None` once the
    /// listener is closed (its scope ended).
    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<()>> {
        match &mut self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Inner::Local(signal) => signal.poll_recv(cx),
            Inner::Remote(object) => {
                let mut byte = [0_u8; 1];
                let mut buf = switchy_async::io::ReadBuf::new(&mut byte);
                match object.poll_read(cx, &mut buf) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Ok(())) if !buf.filled().is_empty() => Poll::Ready(Some(())),
                    Poll::Ready(_) => Poll::Ready(None),
                }
            }
        }
    }

    /// Wait for the next delivery; `None` once the listener is closed.
    pub async fn recv(&mut self) -> Option<()> {
        std::future::poll_fn(|cx| self.poll_recv(cx)).await
    }
}

/// Whether this process was started with `kind` ignored, as `nohup` does with
/// `SIGHUP`, and a script with the `SIGINT` of what it starts with `&`: whoever
/// did that does not mean the signal for this process. Only an answer before
/// anything here listens for it.
///
/// # Errors
/// The system does not say.
pub fn ignored(kind: SignalKind) -> io::Result<bool> {
    super::inherited_signals::ignored(kind)
}

/// Wait for the next interrupt (`SIGINT`; Ctrl-C on Windows). Needs
/// [`super::io::HostIo::Signal`].
///
/// # Errors
/// As [`Signal::new`], or the listener closed (its scope ended) before a
/// delivery.
pub async fn ctrl_c() -> io::Result<()> {
    Signal::new(SignalKind::Interrupt)?
        .recv()
        .await
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "signal listener closed"))
}
