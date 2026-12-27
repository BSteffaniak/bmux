//! Waiting until a program has finished reacting, without guessing a sleep.
//!
//! A program has settled when it has written no output for a quiet window
//! and (on Linux and macOS) the processes in its terminal's foreground
//! process group have used no CPU in that window and none is running or
//! waiting for a CPU. A computation that prints nothing, or a program a busy
//! machine has not yet scheduled, is therefore still "busy". A compile or a
//! computation that prints nothing is therefore still "busy", and a program
//! blocked reading its terminal is "idle" as soon as it stops drawing.

use std::time::{Duration, Instant};

use bmux_error::Result;
use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4 as execution;
use serde::Serialize;

use super::session::{self, Connection, SessionRecord};

#[derive(Debug, Clone, Copy)]
pub struct SettleOptions {
    /// How long output and CPU must stay still.
    pub quiet: Duration,
    /// Give up after this long and report the program as busy.
    pub timeout: Duration,
}

impl SettleOptions {
    pub const fn new(quiet: Duration, timeout: Duration) -> Self {
        Self { quiet, timeout }
    }
}

/// How a wait for the program ended.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Settled {
    /// Output and CPU were quiet for the quiet window.
    Idle {
        after_ms: u64,
        /// Set when a foreground process is quiet because it waits for
        /// something other than input (a timer, a pipe, the network).
        #[serde(skip_serializing_if = "Option::is_none")]
        waiting_on: Option<String>,
    },
    /// The program exited.
    Exited {
        after_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        signal: Option<String>,
    },
    /// Still active when the timeout ran out.
    Busy { after_ms: u64, reason: String },
}

impl Settled {
    pub const fn exited(&self) -> bool {
        matches!(self, Self::Exited { .. })
    }

    /// One line for a report.
    pub fn describe(&self) -> String {
        match self {
            Self::Idle {
                after_ms,
                waiting_on: None,
            } => format!("settled after {after_ms}ms"),
            Self::Idle {
                after_ms,
                waiting_on: Some(waiting),
            } => format!(
                "quiet after {after_ms}ms, but not waiting for input: {waiting}; use `wait --text` or `wait --exit` for the outcome"
            ),
            Self::Exited {
                after_ms,
                exit_code,
                signal,
            } => {
                let how = match (exit_code, signal) {
                    (_, Some(signal)) => format!("killed by {}", signal_name(signal)),
                    (Some(code), None) => format!("exit code {code}"),
                    (None, None) => "exit status unknown".to_owned(),
                };
                format!("program EXITED ({how}) after {after_ms}ms")
            }
            Self::Busy { after_ms, reason } => {
                format!("still busy after {after_ms}ms ({reason})")
            }
        }
    }
}

/// `SIGTERM (15)` for a signal number; other descriptions as given.
fn signal_name(signal: &str) -> String {
    let name = match signal.trim().parse::<u32>() {
        Ok(1) => "SIGHUP",
        Ok(2) => "SIGINT",
        Ok(3) => "SIGQUIT",
        Ok(4) => "SIGILL",
        Ok(6) => "SIGABRT",
        Ok(7) => "SIGBUS",
        Ok(8) => "SIGFPE",
        Ok(9) => "SIGKILL",
        Ok(11) => "SIGSEGV",
        Ok(13) => "SIGPIPE",
        Ok(15) => "SIGTERM",
        _ => return signal.to_owned(),
    };
    format!("{name} ({})", signal.trim())
}

pub fn exited_from_status(status: &execution::TerminalExecutionStatus, after: Duration) -> Settled {
    Settled::Exited {
        after_ms: millis(after),
        exit_code: status.exit_code,
        signal: status.signal.clone(),
    }
}

pub fn is_running(status: &execution::TerminalExecutionStatus) -> bool {
    status.phase == execution::TerminalExecutionPhase::Running
}

/// Wait until the program settles, exits, or the timeout passes.
pub async fn settle(
    client: &mut Connection,
    record: &SessionRecord,
    options: SettleOptions,
) -> Result<Settled> {
    let start = Instant::now();
    // The pane runtime learns the program's pid as it starts: ask until it knows.
    let mut pid = session::program_pid(client, record).await;
    let mut last_change = start;
    let mut last_watermark = None;
    let mut last_cpu = None;
    let mut reason = "drawing output";
    let mut next_cpu_check = start;
    let mut waiting_on = None;
    loop {
        let status = session::status(client, record).await?;
        if !is_running(&status) {
            // Give the last output a moment to reach the screen.
            if !status.output_drained {
                crate::rt::sleep(Duration::from_millis(20)).await;
                let status = session::status(client, record).await?;
                return Ok(exited_from_status(&status, start.elapsed()));
            }
            return Ok(exited_from_status(&status, start.elapsed()));
        }
        let now = Instant::now();
        if last_watermark != Some(status.output_watermark) {
            if last_watermark.is_some() {
                last_change = now;
                reason = "still drawing output";
            }
            last_watermark = Some(status.output_watermark);
        }
        if now >= next_cpu_check {
            next_cpu_check = now + Duration::from_millis(60);
            if pid.is_none() {
                pid = session::program_pid(client, record).await;
            }
            if let Some(cpu) = pid.and_then(foreground_activity) {
                if cpu.running || last_cpu.is_some_and(|ticks| ticks != cpu.ticks) {
                    last_change = now;
                    reason = "still using CPU without drawing";
                }
                last_cpu = Some(cpu.ticks);
                waiting_on = cpu.waiting_on;
            }
        }
        if now.duration_since(last_change) >= options.quiet {
            return Ok(Settled::Idle {
                after_ms: millis(start.elapsed()),
                waiting_on,
            });
        }
        if start.elapsed() >= options.timeout {
            return Ok(Settled::Busy {
                after_ms: millis(start.elapsed()),
                reason: reason.to_owned(),
            });
        }
        crate::rt::sleep(Duration::from_millis(15)).await;
    }
}

pub fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// CPU use of the terminal's foreground process group.
#[derive(Debug, Clone)]
struct Activity {
    ticks: u64,
    running: bool,
    /// A process blocked on something other than input, described.
    waiting_on: Option<String>,
}

/// The activity of `pid`'s terminal foreground process group.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn foreground_activity(pid: u32) -> Option<Activity> {
    group_activity(foreground_group(pid)?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn foreground_activity(_pid: u32) -> Option<Activity> {
    None
}

/// The foreground process group of `pid`'s controlling terminal.
#[cfg(target_os = "linux")]
fn foreground_group(pid: u32) -> Option<i64> {
    Some(read_stat(pid)?.tpgid).filter(|group| *group > 0)
}

/// CPU use, runnable state and non-input waits of every process in `group`.
/// A process counts as running while it is runnable, scheduled or not.
#[cfg(target_os = "linux")]
fn group_activity(group: i64) -> Option<Activity> {
    let mut activity = Activity {
        ticks: 0,
        running: false,
        waiting_on: None,
    };
    for entry in std::fs::read_dir("/proc").ok()?.filter_map(Result::ok) {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Some(stat) = read_stat(pid) else {
            continue;
        };
        if stat.pgrp == group {
            activity.ticks = activity.ticks.saturating_add(stat.ticks);
            activity.running |= stat.state == 'R';
            if activity.waiting_on.is_none()
                && let Some(wait) = std::fs::read_to_string(format!("/proc/{pid}/wchan"))
                    .ok()
                    .as_deref()
                    .and_then(non_input_wait)
            {
                activity.waiting_on = Some(format!("`{}` is {wait}", stat.comm));
            }
        }
    }
    Some(activity)
}

/// The foreground process group of `pid`'s controlling terminal.
#[cfg(target_os = "macos")]
fn foreground_group(pid: u32) -> Option<i64> {
    let info: libc::proc_bsdinfo = mac::pid_info(pid, libc::PROC_PIDTBSDINFO)?;
    Some(i64::from(info.e_tpgid)).filter(|group| *group > 0)
}

/// CPU use and runnable state of every process in `group`, the same
/// accounting Linux reads from `/proc`: CPU time in 10 ms ticks (Linux's
/// `USER_HZ`), and running while any thread is runnable, scheduled or not.
/// macOS has no wait channel to say what a quiet process waits for.
#[cfg(target_os = "macos")]
fn group_activity(group: i64) -> Option<Activity> {
    let mut activity = Activity {
        ticks: 0,
        running: false,
        waiting_on: None,
    };
    let mut nanos: u128 = 0;
    for pid in mac::group_members(group)? {
        // A member may exit between listing and reading: skip it.
        let Some(task) = mac::pid_info::<libc::proc_taskinfo>(pid, libc::PROC_PIDTASKINFO) else {
            continue;
        };
        nanos = nanos.saturating_add(mac::cpu_nanos(
            task.pti_total_user.saturating_add(task.pti_total_system),
        ));
        activity.running |= task.pti_numrunning > 0;
    }
    activity.ticks = u64::try_from(nanos / 10_000_000).unwrap_or(u64::MAX);
    Some(activity)
}

#[cfg(target_os = "macos")]
pub(super) mod mac {
    use std::sync::OnceLock;

    /// From `<sys/proc_info.h>`; libc does not export them.
    const PROC_ALL_PIDS: u32 = 1;
    const PROC_PGRP_ONLY: u32 = 2;

    /// One `proc_pidinfo` flavor for `pid`, or `None` when it is gone or
    /// not ours to read.
    pub fn pid_info<T>(pid: u32, flavor: libc::c_int) -> Option<T> {
        let size = libc::c_int::try_from(std::mem::size_of::<T>()).ok()?;
        let mut info = std::mem::MaybeUninit::<T>::zeroed();
        // SAFETY: the buffer is `size` writable bytes, and the kernel fills
        // exactly the plain-data struct the flavor names.
        let written = unsafe {
            libc::proc_pidinfo(
                libc::c_int::try_from(pid).ok()?,
                flavor,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        // SAFETY: a full-size reply initialised every byte; `T` is plain
        // data, so the zeroed bytes of a shorter reply are never read.
        (written == size).then(|| unsafe { info.assume_init() })
    }

    /// The pids in process group `group`.
    pub fn group_members(group: i64) -> Option<Vec<u32>> {
        list_pids(PROC_PGRP_ONLY, u32::try_from(group).ok()?)
    }

    /// The pids of every process.
    pub fn all_pids() -> Option<Vec<u32>> {
        list_pids(PROC_ALL_PIDS, 0)
    }

    fn list_pids(kind: u32, of: u32) -> Option<Vec<u32>> {
        let pid_size = std::mem::size_of::<libc::pid_t>();
        // Room for them plus headroom for processes started meanwhile.
        // SAFETY: a null buffer asks only for the size needed.
        let needed = unsafe { libc::proc_listpids(kind, of, std::ptr::null_mut(), 0) };
        let capacity = usize::try_from(needed).ok()? / pid_size + 16;
        let mut pids: Vec<libc::pid_t> = vec![0; capacity];
        let bytes = libc::c_int::try_from(capacity * pid_size).ok()?;
        // SAFETY: the buffer holds `bytes` writable bytes of pids.
        let written = unsafe { libc::proc_listpids(kind, of, pids.as_mut_ptr().cast(), bytes) };
        let count = usize::try_from(written).ok()? / pid_size;
        pids.truncate(count);
        Some(
            pids.into_iter()
                .filter_map(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid != 0)
                .collect(),
        )
    }

    /// Task CPU times count Mach absolute-time units (nanoseconds on Intel,
    /// 125/3 ns on Apple silicon): scale them by the timebase. libc marks
    /// its timebase binding deprecated only in favour of the `mach2` crate,
    /// which binds the same call; this crate does not otherwise need `mach2`.
    #[allow(deprecated)]
    pub fn cpu_nanos(units: u64) -> u128 {
        static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();
        let (numer, denom) = *TIMEBASE.get_or_init(|| {
            let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
            // SAFETY: `info` is a valid out-pointer for the call.
            let status = unsafe { libc::mach_timebase_info(&raw mut info) };
            if status == 0 && info.numer != 0 && info.denom != 0 {
                (info.numer, info.denom)
            } else {
                (1, 1)
            }
        });
        u128::from(units) * u128::from(numer) / u128::from(denom)
    }
}

/// What a kernel wait channel says a quiet process waits for, when it is
/// clearly not terminal input. Ambiguous waits (poll, epoll, futexes) are
/// left alone: a program may be polling its terminal among other things.
#[cfg(target_os = "linux")]
fn non_input_wait(wchan: &str) -> Option<&'static str> {
    let wchan = wchan.trim();
    if wchan.contains("nanosleep") {
        Some("sleeping on a timer")
    } else if wchan == "pipe_read" || wchan == "pipe_write" {
        Some("waiting on a pipe")
    } else if matches!(
        wchan,
        "sk_wait_data" | "inet_csk_accept" | "tcp_recvmsg_locked" | "inet_wait_for_connect"
    ) {
        Some("waiting on the network")
    } else if wchan.starts_with("flock") || wchan == "locks_lock_inode_wait" {
        Some("waiting for a file lock")
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
struct ProcStat {
    comm: String,
    state: char,
    pgrp: i64,
    tpgid: i64,
    ticks: u64,
}

#[cfg(target_os = "linux")]
fn read_stat(pid: u32) -> Option<ProcStat> {
    parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

#[cfg(target_os = "linux")]
fn parse_stat(text: &str) -> Option<ProcStat> {
    // The command name may hold spaces and parentheses: fields follow the last ')'.
    let close = text.rfind(')')?;
    let comm = text.get(text.find('(')? + 1..close)?.to_owned();
    let fields: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    Some(ProcStat {
        comm,
        state: fields.first()?.chars().next()?,
        pgrp: fields.get(2)?.parse().ok()?,
        tpgid: fields.get(5)?.parse().ok()?,
        ticks: fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn stat_fields_follow_the_last_parenthesis() {
        let stat = parse_stat(
            "42 (my (odd) app) S 1 40 40 34816 40 4194304 1 2 3 4 17 5 0 0 20 0 1 0 1 1 1",
        )
        .unwrap();
        assert_eq!(stat.comm, "my (odd) app");
        assert_eq!(stat.state, 'S');
        assert_eq!(stat.pgrp, 40);
        assert_eq!(stat.tpgid, 40);
        assert_eq!(stat.ticks, 22);
    }

    #[test]
    fn only_clear_non_input_waits_are_named() {
        assert_eq!(
            non_input_wait("hrtimer_nanosleep\n"),
            Some("sleeping on a timer")
        );
        assert_eq!(non_input_wait("pipe_read"), Some("waiting on a pipe"));
        assert_eq!(non_input_wait("do_sys_poll"), None);
        assert_eq!(non_input_wait("wait_woken"), None);
        assert_eq!(non_input_wait("do_wait"), None);
    }

    #[test]
    fn own_process_is_readable() {
        assert!(read_stat(std::process::id()).is_some());
    }
}

/// Process-group accounting against real processes, on both platforms that
/// have it. Each child runs in a process group of its own, as a terminal's
/// foreground job does.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod activity_tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use super::group_activity;

    /// Far beyond any realistic time: only stops a broken test from hanging.
    const HANG_GUARD: Duration = Duration::from_secs(120);

    /// A shell in its own process group running `script`, once it has
    /// printed its first line.
    struct GroupChild(Child);

    impl GroupChild {
        fn start(script: &str) -> Self {
            let mut child = Command::new("/bin/sh")
                .args(["-c", script])
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn sh");
            let mut line = String::new();
            BufReader::new(child.stdout.as_mut().expect("stdout"))
                .read_line(&mut line)
                .expect("read ready line");
            assert_eq!(line.trim(), "ready");
            Self(child)
        }

        fn group(&self) -> i64 {
            i64::from(self.0.id())
        }
    }

    impl Drop for GroupChild {
        fn drop(&mut self) {
            // The whole group: a background member outlives its shell.
            if let Ok(group) = libc::pid_t::try_from(self.0.id()) {
                // SAFETY: plain signal to a process group this test created.
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_silent_computation_is_running() {
        // Prints nothing after `ready`, and never blocks: whether or not a
        // loaded machine has scheduled it, it stays runnable.
        let child = GroupChild::start("echo ready; while :; do :; done");
        let activity = group_activity(child.group()).expect("group readable");
        assert!(activity.running, "{activity:?}");
    }

    #[test]
    fn a_computation_accumulates_cpu_ticks() {
        let child = GroupChild::start("echo ready; while :; do :; done");
        let first = group_activity(child.group()).expect("group readable").ticks;
        let started = Instant::now();
        loop {
            let ticks = group_activity(child.group()).expect("group readable").ticks;
            if ticks > first {
                break;
            }
            assert!(started.elapsed() < HANG_GUARD, "CPU time never advanced");
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_program_blocked_on_input_is_idle() {
        let mut child = GroupChild::start("echo ready; read line; echo got $line");
        // Once the shell reaches its blocking read it is neither runnable
        // nor using CPU: two samples in a row agree, as `settle` requires.
        let started = Instant::now();
        let mut last = None;
        loop {
            let activity = group_activity(child.group()).expect("group readable");
            if !activity.running && last == Some(activity.ticks) {
                break;
            }
            last = Some(activity.ticks);
            assert!(started.elapsed() < HANG_GUARD, "never went idle");
            std::thread::yield_now();
        }
        // Input wakes it; it finishes.
        writeln!(child.0.stdin.as_mut().expect("stdin"), "x").expect("write input");
        assert!(child.0.wait().expect("wait").success());
    }

    #[test]
    fn a_group_counts_every_member() {
        // The leader blocks reading its input; the background member says
        // `ready` from inside its subshell, so it is past its fork, and then
        // never stops computing: the group is running at every sample.
        let child = GroupChild::start("(echo ready; while :; do :; done) & read line");
        for _ in 0..50 {
            let activity = group_activity(child.group()).expect("group readable");
            assert!(activity.running, "{activity:?}");
            std::thread::yield_now();
        }
    }
}
