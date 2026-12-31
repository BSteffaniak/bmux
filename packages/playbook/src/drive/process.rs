//! The processes of a drive session, known by more than their number, so that
//! ending one does not end another process that got its number later.
//!
//! Known on Linux and macOS. Elsewhere no process is identified, and nothing
//! here ends one.

use std::io;
use std::time::{Duration, Instant};

use bmux_error::{Context as _, Result};
use serde::{Deserialize, Serialize};

/// A process: its number, and when it started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    started: Started,
}

/// When a process started. Times of different boots do not compare.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Started {
    boot: String,
    /// In the system's own unit.
    at: u64,
}

impl Started {
    /// Whether a process that started then, and whose session has the number of a leader that
    /// started at `leader` and is gone, was that leader's. It was not when it is older: the
    /// number is that of another session, whose leader has exited too.
    ///
    /// # Errors
    /// Fails when it seems older, but `clock_steps`: start times are read from a clock that can
    /// be set back.
    fn followed(&self, leader: &Self, clock_steps: bool) -> io::Result<bool> {
        if self.boot != leader.boot {
            return Ok(false);
        }
        if self.at < leader.at && clock_steps {
            return Err(io::Error::other(
                "it seems older than the program, or the clock was set back",
            ));
        }
        Ok(self.at >= leader.at)
    }
}

impl ProcessIdentity {
    /// The process that has the number `pid` now.
    pub fn of(pid: u32) -> Option<Self> {
        let started = system::started(pid).ok()??;
        Some(Self { pid, started })
    }

    /// Whether this process still runs, also when the system does not say. One that has exited
    /// and that its parent has not collected does not.
    pub fn alive(&self) -> bool {
        system::started(self.pid)
            .map_or(true, |started| started.is_some_and(|at| at == self.started))
    }

    /// Those of the terminal session this process leads that still run: itself and what it
    /// started, but for what left the session. They stay members once it has exited.
    ///
    /// # Errors
    /// Fails when a member cannot be told from a process that got its number later.
    pub fn session(&self) -> Result<Vec<Self>> {
        let leader = system::started(self.pid)
            .with_context(|| format!("process {} cannot be identified", self.pid))?;
        // While the session has members its number is not given out again.
        if leader
            .as_ref()
            .is_some_and(|started| *started != self.started)
        {
            return Ok(Vec::new());
        }
        let mut members = Vec::new();
        for pid in system::pids().context("the running processes cannot be listed")? {
            let is_member = || system::session_of(pid) == Some(self.pid);
            if !is_member() {
                continue;
            }
            // Asked again after that: a process that gets the number in between is not the one
            // identified here.
            let started = system::started(pid);
            if !is_member() {
                continue;
            }
            let unidentified =
                || format!("process {pid} of the program's session cannot be identified");
            if let Some(started) = started.with_context(unidentified)? {
                // With its leader there, the session is this one, whatever the times say.
                if leader.is_none()
                    && !started
                        .followed(&self.started, system::CLOCK_STEPS)
                        .with_context(unidentified)?
                {
                    return Ok(Vec::new());
                }
                members.push(Self { pid, started });
            }
        }
        Ok(members)
    }

    /// Ask it to end. A process that is stopped goes on first, or it would not hear.
    fn ask_to_end(&self) {
        #[cfg(unix)]
        for signal in [libc::SIGTERM, libc::SIGCONT] {
            self.signal(signal);
        }
    }

    fn kill(&self) {
        #[cfg(unix)]
        self.signal(libc::SIGKILL);
    }

    #[cfg(unix)]
    fn signal(&self, signal: libc::c_int) {
        // 0 and negative numbers would name whole groups.
        if let Ok(pid @ 1..) = libc::pid_t::try_from(self.pid)
            && Self::of(self.pid).as_ref() == Some(self)
        {
            // SAFETY: kill takes no pointers. Its failure shows in the process staying alive.
            unsafe { libc::kill(pid, signal) };
        }
    }
}

/// Wait until `process` has ended. Returns whether that came within `limit`.
pub async fn wait_for_exit(process: &ProcessIdentity, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while process.alive() {
        if Instant::now() >= deadline {
            return false;
        }
        crate::rt::sleep(POLL_INTERVAL).await;
    }
    true
}

/// End `process`: ask, and kill it when it still runs after `grace`. Returns whether it ended.
pub async fn end(process: &ProcessIdentity, grace: Duration) -> bool {
    process.ask_to_end();
    if wait_for_exit(process, grace).await {
        return true;
    }
    process.kill();
    wait_for_exit(process, KILL_LIMIT).await
}

/// Kill what still runs of the session `leader` leads, or led, after `grace`. Returns the
/// numbers of the killed processes.
///
/// # Errors
/// Fails when a member still runs afterwards, or cannot be identified.
pub async fn end_session_of(leader: &ProcessIdentity, grace: Duration) -> Result<Vec<u32>> {
    let start = Instant::now();
    let mut killed = Vec::new();
    loop {
        // Read again each time: a member may have started another before it was killed.
        let members = leader.session()?;
        if members.is_empty() {
            return Ok(killed);
        }
        if start.elapsed() >= grace {
            let pids: Vec<_> = members.iter().map(|one| one.pid.to_string()).collect();
            bmux_error::ensure!(
                start.elapsed() < grace + KILL_LIMIT,
                "the program still runs after SIGKILL (process {})",
                pids.join(", ")
            );
            for member in &members {
                member.kill();
                if !killed.contains(&member.pid) {
                    killed.push(member.pid);
                }
            }
        }
        crate::rt::sleep(POLL_INTERVAL).await;
    }
}

const POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How long a killed process has to end.
const KILL_LIMIT: Duration = Duration::from_secs(5);

/// `Ok(None)` of `started` means that no process has the number, or one that has exited; an
/// error that there is one the system does not tell more about.
#[cfg(target_os = "linux")]
mod system {
    use super::{Started, io};

    /// Start times count from boot.
    pub const CLOCK_STEPS: bool = false;

    pub fn started(pid: u32) -> io::Result<Option<Started>> {
        let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            // The second while reading, when it is collected in between.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let unreadable = || io::Error::other(format!("/proc/{pid}/stat is not understood"));
        // The command name may hold spaces and parentheses: fields follow the last ')'.
        let (_, fields) = stat.rsplit_once(')').ok_or_else(unreadable)?;
        let mut fields = fields.split_whitespace();
        if matches!(fields.next().ok_or_else(unreadable)?, "Z" | "X") {
            return Ok(None);
        }
        let ticks = fields.nth(18).and_then(|ticks| ticks.parse().ok());
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        Ok(Some(Started {
            boot: boot.trim().to_owned(),
            at: ticks.ok_or_else(unreadable)?,
        }))
    }

    pub fn pids() -> io::Result<Vec<u32>> {
        let mut pids = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            pids.extend(
                entry?
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok()),
            );
        }
        Ok(pids)
    }

    pub use super::unix::session_of;
}

#[cfg(target_os = "macos")]
mod system {
    use super::super::settle::mac;
    use super::{Started, io};

    /// Start times are those of the wall clock.
    pub const CLOCK_STEPS: bool = true;

    /// The start of `struct kinfo_proc` from `<sys/sysctl.h>`, which libc does not export. It
    /// begins with a `struct extern_proc` (`<sys/proc.h>`).
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KinfoProc {
        start: libc::timeval,
        vmspace: u64,
        sigacts: u64,
        flag: i32,
        status: i8,
        rest: [u8; SIZE - 37],
    }

    const SIZE: usize = 648;
    const _: () = assert!(std::mem::size_of::<KinfoProc>() == SIZE);
    const _: () = assert!(std::mem::offset_of!(KinfoProc, status) == 36);

    /// `SZOMB` from `<sys/proc.h>`.
    const ZOMBIE: i8 = 5;

    /// Through `sysctl`, as `ps` does: `proc_pidinfo` does not tell of other users' processes,
    /// such as what `sudo` runs.
    pub fn started(pid: u32) -> io::Result<Option<Started>> {
        let number = libc::c_int::try_from(pid).map_err(io::Error::other)?;
        let mut name = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, number];
        let mut info = std::mem::MaybeUninit::<KinfoProc>::zeroed();
        let mut size = SIZE;
        // SAFETY: `name` holds 4 numbers, and `info` `size` writable bytes.
        let result = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                4,
                info.as_mut_ptr().cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if size == 0 {
            return Ok(None);
        }
        if size != SIZE {
            return Err(io::Error::other("a process record of another size"));
        }
        // SAFETY: plain data, of which the kernel filled every byte.
        let info = unsafe { info.assume_init() };
        if info.status == ZOMBIE {
            return Ok(None);
        }
        let seconds = u64::try_from(info.start.tv_sec).map_err(io::Error::other)?;
        let micros = u64::try_from(info.start.tv_usec).map_err(io::Error::other)?;
        Ok(Some(Started {
            boot: boot()?,
            at: seconds * 1_000_000 + micros,
        }))
    }

    fn boot() -> io::Result<String> {
        let mut text = [0_u8; 64];
        let mut size = text.len();
        // SAFETY: the name ends with NUL, and `text` holds `size` writable bytes.
        let result = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                text.as_mut_ptr().cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        let text = std::ffi::CStr::from_bytes_until_nul(&text).map_err(io::Error::other)?;
        Ok(text.to_string_lossy().into_owned())
    }

    pub fn pids() -> io::Result<Vec<u32>> {
        mac::all_pids().ok_or_else(io::Error::last_os_error)
    }

    pub use super::unix::session_of;
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod system {
    use super::{Started, io};

    pub const CLOCK_STEPS: bool = false;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "same signature as where it can fail"
    )]
    pub const fn started(_pid: u32) -> io::Result<Option<Started>> {
        Ok(None)
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "same signature as where it can fail"
    )]
    pub const fn pids() -> io::Result<Vec<u32>> {
        Ok(Vec::new())
    }

    pub const fn session_of(_pid: u32) -> Option<u32> {
        None
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    /// The leader of the terminal session `pid` is in.
    pub fn session_of(pid: u32) -> Option<u32> {
        // SAFETY: getsid takes no pointers.
        let session = unsafe { libc::getsid(libc::pid_t::try_from(pid).ok()?) };
        u32::try_from(session).ok()
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    #[cfg(not(feature = "simulator"))]
    use std::io::BufRead as _;
    #[cfg(not(feature = "simulator"))]
    use std::os::unix::process::CommandExt as _;
    #[cfg(not(feature = "simulator"))]
    use std::process::{Child, Command, Stdio};

    #[cfg(not(feature = "simulator"))]
    const LIMIT: Duration = Duration::from_secs(10);

    /// A shell that leads a session of its own, once it said that it runs.
    #[cfg(not(feature = "simulator"))]
    fn session(script: &str) -> (Child, ProcessIdentity) {
        let mut command = Command::new("sh");
        command.args(["-c", script]).stdout(Stdio::piped());
        // SAFETY: setsid is async-signal-safe and takes nothing.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let identity = ProcessIdentity::of(child.id()).unwrap();
        (child, identity)
    }

    /// `identity` as if it had started that much later.
    #[cfg(not(feature = "simulator"))]
    fn later(identity: &ProcessIdentity) -> ProcessIdentity {
        let mut other = identity.clone();
        other.started.at += 1_000_000;
        other
    }

    // Not in simulator builds: it waits for a real program.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test]
    async fn a_number_used_again_is_another_process() {
        let (mut child, identity) = session("echo up; exec sleep 600");
        assert!(identity.alive());
        // The same number, held by a process that started at another time.
        let other = later(&identity);
        assert!(!other.alive() && other.session().unwrap().is_empty());
        assert!(end(&other, Duration::ZERO).await, "it is gone already");
        let killed = end_session_of(&other, Duration::ZERO).await.unwrap();
        assert!(killed.is_empty(), "{killed:?}");
        assert!(identity.alive(), "the process with its number goes on");
        child.kill().unwrap();
        assert!(wait_for_exit(&identity, LIMIT).await);
        child.wait().unwrap();
    }

    // Not in simulator builds: it waits for a real program.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test]
    async fn a_process_that_ignores_the_request_is_killed_with_its_session() {
        let (mut child, identity) = session("trap '' TERM HUP; sleep 600 & echo up; wait");
        let members = identity.session().unwrap();
        assert_eq!(members.len(), 2, "{members:?}");
        assert!(end(&identity, Duration::from_millis(200)).await);
        let sleeper = members.into_iter().find(|one| *one != identity).unwrap();
        assert!(sleeper.alive(), "only the process itself was ended");
        // The rest of the session is known without its leader, collected or not.
        assert_eq!(identity.session().unwrap(), std::slice::from_ref(&sleeper));
        child.wait().unwrap();
        assert_eq!(identity.session().unwrap(), std::slice::from_ref(&sleeper));
        // It started before this leader, so it is in the session of an earlier one, where the
        // clock does not leave that open.
        let earlier = later(&identity).session();
        if system::CLOCK_STEPS {
            let error = format!("{:#}", earlier.unwrap_err());
            assert!(error.contains(&sleeper.pid.to_string()), "{error}");
        } else {
            assert!(earlier.unwrap().is_empty());
        }
        let mut rebooted = identity.clone();
        rebooted.started.boot = "earlier".into();
        assert!(rebooted.session().unwrap().is_empty());
        assert!(sleeper.alive());
        let killed = end_session_of(&identity, Duration::ZERO).await.unwrap();
        assert_eq!(killed, [sleeper.pid]);
        assert!(!sleeper.alive());
    }

    // Not in simulator builds: it waits for a real program.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test]
    async fn a_stopped_process_hears_the_request() {
        let (mut child, identity) =
            session("trap 'exit 7' TERM; echo up; while :; do sleep 0.1; done");
        identity.signal(libc::SIGSTOP);
        assert!(end(&identity, LIMIT).await);
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn a_clock_set_back_leaves_open_whose_a_process_is() {
        let at = |boot: &str, at| Started {
            boot: boot.into(),
            at,
        };
        let leader = at("now", 10);
        for clock_steps in [false, true] {
            let followed = |one: Started| one.followed(&leader, clock_steps);
            assert!(followed(at("now", 10)).unwrap());
            assert!(followed(at("now", 11)).unwrap());
            assert!(!followed(at("earlier", 11)).unwrap());
        }
        assert!(!at("now", 9).followed(&leader, false).unwrap());
        at("now", 9).followed(&leader, true).unwrap_err();
    }

    /// Such as what `sudo` runs. It is known to run, though a signal to it is refused.
    #[test]
    fn a_process_of_another_user_is_identified() {
        let first = ProcessIdentity::of(1).expect("the first process");
        assert!(first.alive());
    }
}
