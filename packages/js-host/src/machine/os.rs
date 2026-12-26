//! What the operating system says about the machine and the process, for Node's `os` and
//! `process`.
#![allow(clippy::disallowed_methods)] // This is the way to it.

use std::io;
use std::net::IpAddr;

/// Memory in bytes.
#[derive(Debug, Default, Clone, Copy)]
pub struct Memory {
    pub total: u64,
    pub free: u64,
}

/// A processor, and the milliseconds it spent for users, at low priority, for the system, idle
/// and with interrupts.
#[derive(Debug, Default)]
pub struct Cpu {
    pub model: String,
    pub speed: u64,
    pub times: [f64; 5],
}

/// An address of a network interface.
#[derive(Debug)]
pub struct Address {
    pub interface: String,
    pub ip: IpAddr,
    pub prefix: u8,
    pub mac: String,
}

/// The names the operating system gives itself and the machine.
#[derive(Debug, Default)]
pub struct Names {
    pub system: String,
    pub release: String,
    pub version: String,
    pub machine: String,
    pub host: String,
}

/// Whose process this is.
#[derive(Debug, Default)]
pub struct User {
    pub name: Option<String>,
    pub home: Option<String>,
    pub shell: Option<String>,
}

pub fn memory() -> Memory {
    let Ok(mut system) = sysinfo::System::new() else {
        return Memory::default();
    };
    system.refresh_memory();
    Memory {
        total: system.total_memory(),
        free: system.available_memory(),
    }
}

/// The memory this process has.
pub fn resident() -> u64 {
    let Ok(mut system) = sysinfo::System::new() else {
        return 0;
    };
    let pid = sysinfo::Pid::from_u32(std::process::id());
    let _ = system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        true,
        sysinfo::ProcessRefreshKind::nothing().with_memory(),
    );
    system.process(pid).map_or(0, sysinfo::Process::memory)
}

/// Seconds since the machine started.
pub fn uptime() -> u64 {
    sysinfo::System::uptime().unwrap_or(0)
}

pub fn load() -> [f64; 3] {
    sysinfo::System::load_average().map_or([0.0; 3], |load| [load.one, load.five, load.fifteen])
}

pub fn cpus() -> Vec<Cpu> {
    let Ok(mut system) = sysinfo::System::new() else {
        return Vec::new();
    };
    system.refresh_cpu_all();
    // Linux counts in hundredths of a second.
    let text = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    let mut lines = text.lines().skip(1).filter(|line| line.starts_with("cpu"));
    let known = system.cpus().iter();
    known
        .map(|cpu| {
            let mut times = [0.0; 5];
            let line = lines.next().unwrap_or_default();
            // In the file, what waits for disks is between idle and interrupts.
            for (at, count) in line.split_ascii_whitespace().skip(1).take(6).enumerate() {
                let place = match at {
                    4 => continue,
                    5 => 4,
                    at => at,
                };
                times[place] = count.parse().unwrap_or(0.0) * 10.0;
            }
            Cpu {
                model: cpu.brand().trim().to_string(),
                speed: cpu.frequency(),
                times,
            }
        })
        .collect()
}

pub fn addresses() -> Vec<Address> {
    let Ok(networks) = sysinfo::Networks::new_with_refreshed_list() else {
        return Vec::new();
    };
    let mut all: Vec<Address> = networks
        .iter()
        .flat_map(|(name, data)| {
            data.ip_networks().iter().map(|network| Address {
                interface: name.to_string_lossy().into_owned(),
                ip: network.addr,
                prefix: network.prefix,
                mac: data.mac_address().to_string(),
            })
        })
        .collect();
    all.sort_by(|a, b| (&a.interface, a.ip).cmp(&(&b.interface, b.ip)));
    all
}

#[cfg(unix)]
pub fn names() -> Names {
    let names = rustix::system::uname();
    let text = |name: &std::ffi::CStr| name.to_string_lossy().into_owned();
    Names {
        system: text(names.sysname()),
        release: text(names.release()),
        version: text(names.version()),
        machine: text(names.machine()),
        host: text(names.nodename()),
    }
}

#[cfg(not(unix))]
pub fn names() -> Names {
    Names {
        system: "Windows_NT".to_string(),
        release: sysinfo::System::os_version().unwrap_or_default(),
        version: sysinfo::System::long_os_version().unwrap_or_default(),
        machine: sysinfo::System::cpu_arch(),
        host: sysinfo::System::host_name().unwrap_or_default(),
    }
}

/// What the list of users says about this one. (Systems that keep it elsewhere have the names in
/// the environment.)
pub fn user() -> User {
    let id = id("getuid").map(|id| id.to_string());
    let list = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    list.lines()
        .map(|line| line.split(':').collect::<Vec<_>>())
        .find(|fields| fields.len() == 7 && id.as_deref() == Some(fields[2]))
        .map_or_else(User::default, |fields| User {
            name: Some(fields[0].to_string()),
            home: Some(fields[5].to_string()),
            shell: Some(fields[6].to_string()),
        })
}

/// The number of the user or group of this process, by the name of the function that tells.
#[cfg(unix)]
pub fn id(which: &str) -> Option<u32> {
    use rustix::process;
    Some(match which {
        "getuid" => process::getuid().as_raw(),
        "geteuid" => process::geteuid().as_raw(),
        "getgid" => process::getgid().as_raw(),
        "getegid" => process::getegid().as_raw(),
        "getppid" => u32::try_from(process::getppid()?.as_raw_pid()).ok()?,
        _ => return None,
    })
}

#[cfg(not(unix))]
pub const fn id(_which: &str) -> Option<u32> {
    None
}

#[cfg(unix)]
pub fn groups() -> Vec<u32> {
    let groups = rustix::process::getgroups().unwrap_or_default();
    groups
        .into_iter()
        .map(rustix::process::Gid::as_raw)
        .collect()
}

#[cfg(not(unix))]
pub const fn groups() -> Vec<u32> {
    Vec::new()
}

/// The rights new files do not get, after setting them if `mask` is given: before that.
#[cfg(unix)]
pub fn umask(mask: Option<u32>) -> u32 {
    use rustix::fs::{Mode, RawMode};
    #[allow(clippy::useless_conversion)] // It is `u16` on macOS.
    let raw = RawMode::try_from(mask.unwrap_or(0) & 0o777).unwrap_or(0);
    let before = rustix::process::umask(Mode::from_raw_mode(raw));
    if mask.is_none() {
        rustix::process::umask(before);
    }
    #[allow(clippy::useless_conversion)] // As above.
    u32::from(before.as_raw_mode())
}

#[cfg(not(unix))]
pub const fn umask(_mask: Option<u32>) -> u32 {
    0
}

/// The processor time of this process, in seconds.
#[cfg(unix)]
pub fn cpu_time() -> f64 {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
    #[allow(clippy::cast_precision_loss)] // Fine for a time.
    let seconds = time.tv_sec as f64;
    #[allow(clippy::cast_precision_loss)] // As above.
    let nanoseconds = time.tv_nsec as f64;
    nanoseconds.mul_add(1e-9, seconds)
}

#[cfg(not(unix))]
pub const fn cpu_time() -> f64 {
    0.0
}

/// Sends a signal, or asks whether that would be possible if it is 0. The error is the system's
/// number, below zero.
#[cfg(unix)]
pub(super) fn kill(pid: i32, signal: i32) -> Result<(), i32> {
    use rustix::io::Errno;
    use rustix::process::{self, Pid, Signal};
    let signal = match signal {
        0 => None,
        signal => Some(Signal::from_named_raw(signal).ok_or(Errno::INVAL)),
    };
    let signal = signal.transpose().map_err(|e| -e.raw_os_error())?;
    let target = Pid::from_raw(pid.saturating_abs());
    let sent = match (target, signal) {
        (None, None) => process::test_kill_current_process_group(),
        (None, Some(signal)) => process::kill_current_process_group(signal),
        (Some(pid_), None) if pid > 0 => process::test_kill_process(pid_),
        (Some(pid_), Some(signal)) if pid > 0 => process::kill_process(pid_, signal),
        (Some(group), None) => process::test_kill_process_group(group),
        (Some(group), Some(signal)) => process::kill_process_group(group, signal),
    };
    sent.map_err(|error| -error.raw_os_error())
}

#[cfg(not(unix))]
pub(super) const fn kill(_pid: i32, _signal: i32) -> Result<(), i32> {
    // libuv's number for `ENOSYS` there.
    Err(-4054)
}

/// The priority of a process (0: this one), after setting it if `priority` is given.
#[cfg(unix)]
pub(super) fn priority(pid: i32, priority: Option<i32>) -> Result<i32, i32> {
    use rustix::io::Errno;
    use rustix::process::{self, Pid};
    let run = || {
        let pid = match pid {
            0 => None,
            pid => Some(Pid::from_raw(pid).filter(|_| pid > 0).ok_or(Errno::SRCH)?),
        };
        if let Some(priority) = priority {
            process::setpriority_process(pid, priority)?;
        }
        process::getpriority_process(pid)
    };
    run().map_err(|error: Errno| -error.raw_os_error())
}

#[cfg(not(unix))]
pub(super) const fn priority(_pid: i32, _priority: Option<i32>) -> Result<i32, i32> {
    Err(-4054)
}

/// Fills `bytes` from the system's own source for keys. There is no other, should it fail.
pub fn fill_random(bytes: &mut [u8]) -> io::Result<()> {
    getrandom::fill(bytes).map_err(io::Error::from)
}
