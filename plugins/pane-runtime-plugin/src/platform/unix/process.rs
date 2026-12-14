use crate::platform::StopAction;
use std::io;

pub(crate) fn supports_cooperative_stop() -> bool {
    true
}

fn foreground_group(master: &bmux_pty::PtyMaster) -> Option<i32> {
    master.foreground_process_group().filter(|group| *group > 0)
}

/// `None` means the live terminal supplies no foreground-group authority.
pub(crate) fn stop_foreground_group(
    master: &bmux_pty::PtyMaster,
    action: StopAction,
) -> io::Result<Option<bool>> {
    let Some(group) = foreground_group(master) else {
        return Ok(None);
    };
    let signal = match action {
        StopAction::Cooperative => libc::SIGTERM,
        StopAction::Force => libc::SIGKILL,
    };
    // SAFETY: the caller retains the live PTY under its ownership fence through
    // this operation; the group comes from that PTY, never a cached numeric PID.
    if unsafe { libc::kill(-group, signal) } == 0 {
        return Ok(Some(true));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(Some(false));
    }
    Err(error)
}

/// Tell the terminal's foreground job its window changed, so it draws again for the size the
/// terminal has. `false` without a foreground group, or when the group has no process left.
pub(crate) fn notify_window_change(master: &bmux_pty::PtyMaster) -> io::Result<bool> {
    let Some(group) = foreground_group(master) else {
        return Ok(false);
    };
    // SAFETY: the caller holds the live PTY; the group comes from that PTY, never a cached
    // numeric PID.
    if unsafe { libc::kill(-group, libc::SIGWINCH) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(false);
    }
    Err(error)
}

/// Reset a newly spawned pane child process back to normal OS scheduling and
/// I/O priority so workloads inside panes do not inherit the server's elevated
/// interactive priority.
///
/// Best-effort: silently ignores errors (for example if the process already
/// exited). Raising Unix nice values from negative back to `0` always succeeds
/// without elevated privileges.
pub(crate) fn reset_child_process_priority(pid: u32) {
    let target = libc::id_t::from(pid);
    // SAFETY: `setpriority` has no memory-safety preconditions.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, target, 0);
        let _ = libc::setpriority(libc::PRIO_PGRP, target, 0);
    }
    #[cfg(target_os = "linux")]
    {
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        // Linux `<linux/ioprio.h>`: `IOPRIO_CLASS_BE` (2) << 13 | default level 4.
        const IOPRIO_DEFAULT_BE: libc::c_int = (2 << 13) | 4;
        if let Ok(who) = libc::c_int::try_from(pid) {
            // SAFETY: `SYS_ioprio_set` takes scalar integer arguments only.
            unsafe {
                let _ = libc::syscall(
                    libc::SYS_ioprio_set,
                    IOPRIO_WHO_PROCESS,
                    who,
                    IOPRIO_DEFAULT_BE,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_child_process_priority_ignores_exited_process() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn short-lived child");
        let pid = child.id();
        let _ = child.wait();
        reset_child_process_priority(pid);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reset_child_process_priority_restores_linux_child_ioprio_to_default() {
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        const IOPRIO_HIGH_BE: libc::c_int = 2 << 13;
        const IOPRIO_DEFAULT_BE: libc::c_int = (2 << 13) | 4;

        // Run in a dedicated thread so the test runner thread's own ioprio is untouched.
        let handle = std::thread::spawn(|| {
            // SAFETY: `SYS_ioprio_set` takes scalar integer arguments only.
            let set_res =
                unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, IOPRIO_HIGH_BE) };
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "sleep 5"])
                .spawn()
                .expect("spawn sleeping child");
            let pid = child.id();
            let who = libc::c_int::try_from(pid).expect("pid fits in c_int");
            // SAFETY: `SYS_ioprio_get` takes scalar integer arguments only.
            let before = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, who) };
            reset_child_process_priority(pid);
            // SAFETY: `SYS_ioprio_get` takes scalar integer arguments only.
            let after = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, who) };
            let _ = child.kill();
            let _ = child.wait();
            (set_res, before, after)
        });

        let (set_res, before, after) = handle.join().expect("worker thread joined");
        if set_res == 0 && before >= 0 && after >= 0 {
            assert_eq!(
                before,
                libc::c_long::from(IOPRIO_HIGH_BE),
                "child should inherit elevated BE:0 ioprio before reset"
            );
            assert_eq!(
                after,
                libc::c_long::from(IOPRIO_DEFAULT_BE),
                "reset_child_process_priority should restore child ioprio to BE:4"
            );
        }
    }
}
