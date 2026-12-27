//! The processes of process groups, read from the kernel: no process-table
//! subprocess, so a loaded machine slows a reading by its scheduling, never
//! into a timeout.
use crate::platform::{ProcessEntry, Unobservable};

/// The machine's process groups. The kernel lists one group on its own, so
/// nothing is read before a group is asked for.
#[cfg(target_os = "macos")]
pub(crate) struct ProcessGroups;

#[cfg(target_os = "macos")]
impl ProcessGroups {
    pub(crate) const fn read() -> Self {
        Self
    }

    /// Every live process of process group `group`, by its command line as
    /// `ps` shows it. A group that no longer exists has no members;
    /// `Unobservable` when the group cannot be read.
    #[allow(
        clippy::unused_self,
        reason = "one signature on every target; others read their table first"
    )]
    pub(crate) fn members(&self, group: i32) -> Result<Vec<ProcessEntry>, Unobservable> {
        Ok(group_pids(group)?
            .into_iter()
            .filter_map(|pid| macos_member(pid, group))
            .collect())
    }
}

/// The pids the kernel lists in `group`, zombies included.
#[cfg(target_os = "macos")]
fn group_pids(group: i32) -> Result<Vec<libc::pid_t>, Unobservable> {
    const PID_SIZE: usize = std::mem::size_of::<libc::pid_t>();
    let mut capacity = 64_usize;
    loop {
        let mut pids = vec![0 as libc::pid_t; capacity];
        let bytes = i32::try_from(capacity * PID_SIZE).map_err(|_| Unobservable)?;
        // SAFETY: the buffer holds exactly `bytes` writable bytes of pids.
        // Unlike `proc_listpids`, this returns how many pids it wrote.
        let written = unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), bytes) };
        let count = usize::try_from(written).map_err(|_| Unobservable)?;
        // A full buffer may have been cut short: read again with more room.
        if count < capacity {
            pids.truncate(count);
            pids.retain(|pid| *pid > 0);
            return Ok(pids);
        }
        if capacity >= 1 << 16 {
            return Err(Unobservable);
        }
        capacity *= 4;
    }
}

/// `pid` as a member of `group`: `None` when it has exited (or is a zombie)
/// or has left the group since it was listed.
#[cfg(target_os = "macos")]
fn macos_member(pid: libc::pid_t, group: i32) -> Option<ProcessEntry> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
    let size = i32::try_from(std::mem::size_of::<libc::proc_bsdshortinfo>()).ok()?;
    // SAFETY: the writable buffer has exactly the advertised record size.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: proc_pidinfo returned the complete initialized record.
    let info = unsafe { info.assume_init() };
    if info.pbsi_status == libc::SZOMB || i32::try_from(info.pbsi_pgid).ok() != Some(group) {
        return None;
    }
    let command = macos_arguments(pid)
        .or_else(|| macos_path(pid))
        .unwrap_or_else(|| {
            let comm = info
                .pbsi_comm
                .iter()
                .map(|byte| byte.to_ne_bytes()[0])
                .take_while(|byte| *byte != 0)
                .collect::<Vec<_>>();
            String::from_utf8_lossy(&comm).into_owned()
        });
    Some(ProcessEntry {
        pid: u32::try_from(pid).ok()?,
        pgid: group,
        state: "S".to_owned(),
        command,
    })
}

/// The kernel's limit on a process's arguments and environment together.
#[cfg(target_os = "macos")]
fn argument_max() -> usize {
    static MAX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut value: libc::c_int = 0;
        let mut size = std::mem::size_of::<libc::c_int>();
        // SAFETY: `value` is writable storage of exactly `size` bytes.
        let result = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&raw mut value).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        usize::try_from(value)
            .ok()
            .filter(|value| result == 0 && *value > 0)
            .unwrap_or(1 << 20)
    })
}

/// `pid`'s arguments (`KERN_PROCARGS2`, where `ps` reads them), joined.
#[cfg(target_os = "macos")]
fn macos_arguments(pid: libc::pid_t) -> Option<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = argument_max();
    let mut buffer = vec![0_u8; size];
    // SAFETY: `buffer` is writable storage of `size` bytes; the kernel
    // writes at most that many and reports how many it wrote.
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return None;
    }
    buffer.truncate(size);
    procargs_command(&buffer)
}

/// The executable's path, for a process whose arguments cannot be read.
#[cfg(target_os = "macos")]
fn macos_path(pid: libc::pid_t) -> Option<String> {
    let mut buffer = vec![0_u8; usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
    let capacity = u32::try_from(buffer.len()).ok()?;
    // SAFETY: the buffer holds exactly `capacity` writable bytes.
    let written = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), capacity) };
    let written = usize::try_from(written)
        .ok()
        .filter(|written| *written > 0)?;
    buffer.truncate(written);
    String::from_utf8(buffer).ok()
}

/// The command line in a `KERN_PROCARGS2` record: `argc`, the executable's
/// path and its padding, then `argc` NUL-terminated arguments (and the
/// environment, which is not part of it).
#[cfg(any(target_os = "macos", test))]
pub(crate) fn procargs_command(record: &[u8]) -> Option<String> {
    let argc = i32::from_ne_bytes(record.get(..4)?.try_into().ok()?);
    let argc = usize::try_from(argc).ok().filter(|argc| *argc > 0)?;
    let rest = record.get(4..)?;
    let rest = &rest[rest.iter().position(|byte| *byte == 0)?..];
    let rest = &rest[rest.iter().position(|byte| *byte != 0)?..];
    let command = rest
        .split(|byte| *byte == 0)
        .take(argc)
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    (!command.trim().is_empty()).then_some(command)
}

/// The machine's processes by process group, from one pass over `/proc`.
/// Linux lists no group on its own: finding one group's members takes that
/// whole pass, so whoever looks at several groups reads this once.
#[cfg(target_os = "linux")]
pub(crate) struct ProcessGroups(Option<std::collections::BTreeMap<i32, Vec<u32>>>);

#[cfg(target_os = "linux")]
impl ProcessGroups {
    /// Asks for each process's group only, a tenth of the work of reading its
    /// `/proc/<pid>/stat`: that is for the few processes of a group looked at.
    pub(crate) fn read() -> Self {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Self(None);
        };
        let mut groups = std::collections::BTreeMap::<i32, Vec<u32>>::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<libc::pid_t>().ok())
            else {
                continue;
            };
            // SAFETY: getpgid has no memory-safety preconditions.
            let group = unsafe { libc::getpgid(pid) };
            // A process that exits while it is read is not a member.
            if group >= 0 {
                groups.entry(group).or_default().push(pid.unsigned_abs());
            }
        }
        Self(Some(groups))
    }

    /// Every live process of process group `group`, by its command line as
    /// `ps` shows it. A group that no longer exists has no members;
    /// `Unobservable` when `/proc` cannot be read.
    pub(crate) fn members(&self, group: i32) -> Result<Vec<ProcessEntry>, Unobservable> {
        let groups = self.0.as_ref().ok_or(Unobservable)?;
        Ok(groups
            .get(&group)
            .into_iter()
            .flatten()
            .filter_map(|pid| linux_member(*pid, group))
            .collect())
    }
}

/// The groups read the long way, from every process's `/proc/<pid>/stat`: what
/// [`ProcessGroups::read`] must agree with.
#[cfg(all(target_os = "linux", test))]
pub(crate) fn groups_by_stat() -> ProcessGroups {
    let mut groups = std::collections::BTreeMap::<i32, Vec<u32>>::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let pid = entry.file_name().to_str().and_then(|name| name.parse().ok());
        if let Some(pid) = pid
            && let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some((state, group, _)) = linux_stat_group(&stat)
            && state != 'Z'
        {
            groups.entry(group).or_default().push(pid);
        }
    }
    ProcessGroups(Some(groups))
}

/// Process `pid`, while it lives and is in process group `group`.
#[cfg(target_os = "linux")]
fn linux_member(pid: u32, group: i32) -> Option<ProcessEntry> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (state, current, name) = linux_stat_group(&stat)?;
    (state != 'Z' && current == group).then(|| ProcessEntry {
        pid,
        pgid: group,
        state: state.to_string(),
        command: std::fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .and_then(|bytes| cmdline_command(&bytes))
            .unwrap_or_else(|| format!("[{name}]")),
    })
}

/// A `/proc/<pid>/stat` line's state, process group and name. The name is
/// parenthesized and may itself hold spaces and parentheses.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_stat_group(stat: &str) -> Option<(char, i32, &str)> {
    let open = stat.find('(')?;
    let (name, suffix) = stat.get(open + 1..)?.rsplit_once(')')?;
    let mut fields = suffix.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _parent = fields.next()?;
    let process_group = fields.next()?.parse().ok()?;
    Some((state, process_group, name))
}

/// A `/proc/<pid>/cmdline`'s arguments, joined as `ps` joins them.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn cmdline_command(bytes: &[u8]) -> Option<String> {
    let command = bytes
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    (!command.is_empty()).then_some(command)
}

/// The machine's processes, from `ps`, where the kernel offers no per-group
/// listing this target reads.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) struct ProcessGroups(Option<Vec<ProcessEntry>>);

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl ProcessGroups {
    pub(crate) fn read() -> Self {
        Self(super::process_table())
    }

    /// Every live process of process group `group`.
    pub(crate) fn members(&self, group: i32) -> Result<Vec<ProcessEntry>, Unobservable> {
        Ok(self
            .0
            .as_ref()
            .ok_or(Unobservable)?
            .iter()
            .filter(|entry| entry.pgid == group && !entry.state.contains('Z'))
            .cloned()
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::foreground_group_members;

    #[test]
    fn procargs_records_give_the_arguments_without_path_or_environment() {
        let mut record = 2_i32.to_ne_bytes().to_vec();
        record.extend_from_slice(b"/usr/local/bin/claude\0\0\0\0claude\0--resume\0HOME=/x\0");
        assert_eq!(
            procargs_command(&record).as_deref(),
            Some("claude --resume")
        );
        assert_eq!(procargs_command(&0_i32.to_ne_bytes()), None);
        assert_eq!(procargs_command(b"\x01"), None);
    }

    #[test]
    fn linux_stat_lines_give_state_group_and_name() {
        assert_eq!(
            linux_stat_group("42 (a (b) c) S 1 40 40 0"),
            Some(('S', 40, "a (b) c"))
        );
        assert_eq!(linux_stat_group("42 (x) Z"), None);
        assert_eq!(
            cmdline_command(b"node\0/opt/claude/cli.js\0").as_deref(),
            Some("node /opt/claude/cli.js")
        );
        assert_eq!(cmdline_command(b""), None);
    }

    /// The members of a real group are listed by command, and a group that
    /// is gone has none.
    #[test]
    fn a_process_groups_members_are_listed_by_command() {
        use std::os::unix::process::CommandExt as _;
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30 & wait"])
            .process_group(0)
            .spawn()
            .unwrap();
        let group = i32::try_from(child.id()).unwrap();
        let deadline = std::time::Instant::now() + bmux_test_support::wait::HANG_GUARD;
        let members = loop {
            let members = foreground_group_members(group).unwrap();
            // The forked child shows the shell's command line until it
            // execs `sleep`; wait for the exec, not just the fork.
            let execed = members.iter().any(|member| member.command == "sleep 30");
            if (members.len() >= 2 && execed) || std::time::Instant::now() > deadline {
                break members;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        // SAFETY: signals the group this test started.
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let _ = child.wait();
        let commands = members
            .iter()
            .map(|member| member.command.as_str())
            .collect::<Vec<_>>();
        assert!(
            commands
                .iter()
                .any(|command| command.starts_with("/bin/sh -c")),
            "{commands:?}"
        );
        assert!(commands.contains(&"sleep 30"), "{commands:?}");
        assert!(members.iter().all(|member| member.pgid == group));
        let deadline = std::time::Instant::now() + bmux_test_support::wait::HANG_GUARD;
        while !foreground_group_members(group).unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the group never emptied"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
