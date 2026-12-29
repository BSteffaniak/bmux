//! Which signals this process was started with ignored: the operating system's
//! answer. No simulated process is started that way.
use super::signal::SignalKind;
use std::io;

#[cfg(all(unix, not(feature = "simulator")))]
pub(super) fn ignored(kind: SignalKind) -> io::Result<bool> {
    let signal = match kind {
        SignalKind::Interrupt => libc::SIGINT,
        SignalKind::Terminate => libc::SIGTERM,
        SignalKind::Hangup => libc::SIGHUP,
        SignalKind::Suspend => libc::SIGTSTP,
        SignalKind::Continue => libc::SIGCONT,
        SignalKind::Quit => libc::SIGQUIT,
        SignalKind::WindowChange => libc::SIGWINCH,
        SignalKind::Logoff | SignalKind::Shutdown => return Ok(false),
    };
    let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: without a new action this only writes the current one to `action`.
    if unsafe { libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call initialized it.
    Ok(unsafe { action.assume_init() }.sa_sigaction == libc::SIG_IGN)
}

#[cfg(not(all(unix, not(feature = "simulator"))))]
#[expect(clippy::unnecessary_wraps, reason = "as the operating system's")]
pub(super) const fn ignored(_kind: SignalKind) -> io::Result<bool> {
    Ok(false)
}
