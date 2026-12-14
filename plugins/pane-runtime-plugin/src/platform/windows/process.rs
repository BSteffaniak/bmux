use crate::platform::StopAction;
use std::io;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use windows_sys::Win32::System::Threading::{
    NORMAL_PRIORITY_CLASS, OpenProcess, PROCESS_SET_INFORMATION, SetPriorityClass,
};

pub(crate) fn supports_cooperative_stop() -> bool {
    // Windows panes run in a Job Object, which can only be terminated as a
    // whole: callers escalate straight to a forced sweep of the job.
    false
}

pub(crate) fn stop_foreground_group(
    _master: &bmux_pty::PtyMaster,
    _action: StopAction,
) -> io::Result<Option<bool>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "PTY process-group signaling is unavailable on this platform; panes are stopped through their job",
    ))
}

/// A console program learns its size from the console itself: there is no window-change
/// signal to send.
pub(crate) fn notify_window_change(_master: &bmux_pty::PtyMaster) -> io::Result<bool> {
    Ok(false)
}

pub(crate) fn send_process_signal(
    _process: &bmux_pane_runtime_state::PaneProcessIdentity,
    _signal: bmux_pane_runtime_state::PaneProcessSignal,
) -> bmux_error::Result<()> {
    bmux_error::bail!("pane process signaling is unsupported on this platform")
}

/// Reset a newly spawned pane child process back to `NORMAL_PRIORITY_CLASS`
/// so workloads inside panes do not inherit the server's elevated priority.
///
/// Best-effort: silently ignores errors (for example if the process already
/// exited or handle access is denied).
pub(crate) fn reset_child_process_priority(pid: u32) {
    // SAFETY: `OpenProcess` has no memory-safety preconditions.
    let handle = unsafe { OpenProcess(PROCESS_SET_INFORMATION, 0, pid) };
    if handle.is_null() {
        return;
    }
    // SAFETY: `OpenProcess` returned a new handle owned exclusively here;
    // `OwnedHandle` closes it via `CloseHandle` on drop.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    // SAFETY: `handle` is a valid process handle opened with `PROCESS_SET_INFORMATION`.
    unsafe {
        let _ = SetPriorityClass(handle.as_raw_handle(), NORMAL_PRIORITY_CLASS);
    }
}
