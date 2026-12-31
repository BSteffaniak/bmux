//! What the operating system says about the machine and the process, for Node's `os` and
//! `process`.
#![allow(clippy::disallowed_methods)] // This is the way to it.

use std::io;
use std::net::IpAddr;
use std::path::PathBuf;

/// Has `socket` give up when nobody answers its first attempt to connect. (Windows 10 has it since
/// version 1709; on others it goes on as usual.)
#[cfg(windows)]
pub fn connect_in_one_attempt(socket: &socket2::Socket) {
    use std::os::windows::io::AsRawSocket as _;
    use windows_sys::Win32::Networking::WinSock::{
        SIO_TCP_INITIAL_RTO, TCP_INITIAL_RTO_NO_SYN_RETRANSMISSIONS, TCP_INITIAL_RTO_PARAMETERS,
        WSAIoctl,
    };
    let wanted = TCP_INITIAL_RTO_PARAMETERS {
        // (That of the system.)
        Rtt: 0,
        #[allow(clippy::cast_possible_truncation)] // The field is a byte, as in C.
        MaxSynRetransmissions: TCP_INITIAL_RTO_NO_SYN_RETRANSMISSIONS as u8,
    };
    let Ok(socket) = usize::try_from(socket.as_raw_socket()) else {
        return;
    };
    let mut written = 0;
    // SAFETY: the socket is open; `wanted` is what this code reads, with its size; nothing is
    // written but the number, and nothing goes on after the call.
    unsafe {
        WSAIoctl(
            socket,
            SIO_TCP_INITIAL_RTO,
            (&raw const wanted).cast(),
            u32::try_from(size_of::<TCP_INITIAL_RTO_PARAMETERS>()).unwrap_or(0),
            std::ptr::null_mut(),
            0,
            &raw mut written,
            std::ptr::null_mut(),
            None,
        );
    }
}

/// The name of the network with number `scope`, as addresses have it after a `%`. (On Windows that
/// is the number.)
#[cfg(unix)]
pub fn network_name(scope: u32) -> Option<String> {
    let mut name = [0; libc::IF_NAMESIZE];
    // SAFETY: the buffer is as long as the system wants it.
    let found = unsafe { libc::if_indextoname(scope, name.as_mut_ptr()) };
    if found.is_null() {
        return None;
    }
    // SAFETY: it was found, so that the buffer has a name that ends with a zero.
    let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
    Some(name.to_string_lossy().into_owned())
}

#[cfg(not(unix))]
pub const fn network_name(_scope: u32) -> Option<String> {
    None
}

/// The number of the network with a name. `None` if there is none.
#[cfg(unix)]
pub fn network_number(name: &str) -> Option<u32> {
    let name = std::ffi::CString::new(name).ok()?;
    // SAFETY: the name ends with a zero, and stays until the end of the call.
    let number = unsafe { libc::if_nametoindex(name.as_ptr()) };
    (number != 0).then_some(number)
}

#[cfg(not(unix))]
pub const fn network_number(_name: &str) -> Option<u32> {
    None
}

/// The addresses of the servers for names: of the networks that are up, the preferred ones first.
#[cfg(windows)]
pub fn name_servers() -> Vec<String> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_FRIENDLY_NAME, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;
    /// How often a list that grew meanwhile is asked for again.
    const ATTEMPTS: usize = 5;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_FRIENDLY_NAME;
    let mut size: u32 = 16 * 1024;
    for _ in 0..ATTEMPTS {
        // (Numbers of 8 bytes, as its entries need to be aligned.)
        let mut room = vec![0_u64; usize::try_from(size).unwrap_or(0).div_ceil(8)];
        let first = room.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: the buffer is as long as it says, and aligned for what is written.
        let result = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                flags,
                std::ptr::null(),
                first,
                &raw mut size,
            )
        };
        if result == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if result != ERROR_SUCCESS {
            return Vec::new();
        }
        let mut found: Vec<(u32, String)> = Vec::new();
        let mut at = first.cast_const();
        // SAFETY: the system made this list in the buffer, which stays until the end of the loop;
        // each entry leads to the next, the last to none.
        while let Some(adapter) = unsafe { at.as_ref() } {
            at = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp {
                continue;
            }
            let mut server = adapter.FirstDnsServerAddress.cast_const();
            // SAFETY: the same for this list.
            while let Some(one) = unsafe { server.as_ref() } {
                server = one.Next;
                let address = one.Address;
                // SAFETY: it is an address with its length, in the same buffer.
                let address = unsafe {
                    socket2::SockAddr::try_init(|storage, length| {
                        let given = address.iSockaddrLength.min(*length);
                        std::ptr::copy_nonoverlapping(
                            address.lpSockaddr.cast::<u8>(),
                            storage.cast::<u8>(),
                            usize::try_from(given).unwrap_or(0),
                        );
                        *length = given;
                        Ok(())
                    })
                };
                let Some(address) = address.ok().and_then(|((), address)| address.as_socket())
                else {
                    continue;
                };
                // (`fec0::/10` is what networks without a server have there.)
                if matches!(address.ip(), IpAddr::V6(ip) if ip.segments()[0] & 0xffc0 == 0xfec0) {
                    continue;
                }
                let metric = if address.is_ipv4() {
                    adapter.Ipv4Metric
                } else {
                    adapter.Ipv6Metric
                };
                let shown = super::datagrams::shown(&address);
                if !found.iter().any(|(_, other)| *other == shown) {
                    found.push((metric, shown));
                }
            }
        }
        found.sort_by_key(|(metric, _)| *metric);
        return found.into_iter().map(|(_, server)| server).collect();
    }
    Vec::new()
}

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

/// The certificates that the user trusts besides those of the system: the file that
/// `NODE_EXTRA_CA_CERTS` names, as for Node. The user says so, not the script.
pub fn extra_certificates() -> Option<(PathBuf, io::Result<Vec<u8>>)> {
    let file = std::env::var_os("NODE_EXTRA_CA_CERTS").filter(|file| !file.is_empty())?;
    let file = PathBuf::from(file);
    let bytes = std::fs::read(&file);
    Some((file, bytes))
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

/// What the system knows about the user of this process.
#[cfg(unix)]
pub fn user() -> User {
    let id = rustix::process::getuid().as_raw().to_string();
    let list = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    list.lines()
        .map(|line| line.split(':').collect::<Vec<_>>())
        .find(|fields| fields.len() == 7 && id == fields[2])
        .map_or_else(user_elsewhere, |fields| User {
            name: Some(fields[0].to_string()),
            home: Some(fields[5].to_string()),
            shell: Some(fields[6].to_string()),
        })
}

/// It is all in the environment.
#[cfg(not(unix))]
pub const fn user() -> User {
    User {
        name: None,
        home: None,
        shell: None,
    }
}

/// [`user`] for one that is not in the file: macOS has only its services there, and networks have
/// their users on a server.
#[cfg(unix)]
fn user_elsewhere() -> User {
    /// Entries are small; the most that is tried.
    const MOST: usize = 1 << 20;
    let text = |start: *const libc::c_char| {
        // SAFETY: what is not null in a found entry is a string in the buffer, which is still
        // there, and ends with a zero.
        (!start.is_null())
            .then(|| unsafe { std::ffi::CStr::from_ptr(start) })
            .map(|text| text.to_string_lossy().into_owned())
    };
    let mut buffer: Vec<libc::c_char> = vec![0; 1 << 12];
    loop {
        // SAFETY: numbers and pointers, for which zero is a value.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        // SAFETY: the entry, the buffer with its length and the result are ours and stay until
        // the end of the loop.
        let error = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                &raw mut entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                &raw mut found,
            )
        };
        if error == libc::ERANGE && buffer.len() < MOST {
            buffer.resize(buffer.len() * 4, 0);
            continue;
        }
        if error != 0 || found.is_null() {
            return User::default();
        }
        return User {
            name: text(entry.pw_name),
            home: text(entry.pw_dir),
            shell: text(entry.pw_shell),
        };
    }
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
    // A signal to this process may come to any of its threads, and elsewhere than on Linux this one
    // goes on for a while then. One to this thread is there before it does.
    if let Some(signal) = signal
        && u32::try_from(pid) == Ok(std::process::id())
    {
        // SAFETY: this takes a number, and has no other demands.
        return match unsafe { libc::raise(signal.as_raw()) } {
            0 => Ok(()),
            _ => Err(-Errno::INVAL.raw_os_error()),
        };
    }
    let target = Pid::from_raw(pid.saturating_abs());
    let own_group = process::getpgrp();
    let is_own_group = pid <= 0 && target.is_none_or(|group| group == own_group);
    let sent = match (target, signal) {
        (None, None) => process::test_kill_current_process_group(),
        (None, Some(signal)) => process::kill_current_process_group(signal),
        (Some(pid_), None) if pid > 0 => process::test_kill_process(pid_),
        (Some(pid_), Some(signal)) if pid > 0 => process::kill_process(pid_, signal),
        (Some(group), None) => process::test_kill_process_group(group),
        (Some(group), Some(signal)) => process::kill_process_group(group, signal),
    };
    sent.map_err(|error| -error.raw_os_error())?;
    // It may be with another thread of this process here, too. If it ends the process, it does so
    // as well when it comes once more, to this thread.
    if let Some(signal) = signal
        && is_own_group
        && is_deadly(signal)
    {
        // SAFETY: as above.
        unsafe { libc::raise(signal.as_raw()) };
    }
    Ok(())
}

/// Whether `signal` ends this process, or is ignored: nothing here hears it, and it does not stop
/// the process, which could then be stopped twice.
#[cfg(unix)]
fn is_deadly(signal: rustix::process::Signal) -> bool {
    use rustix::process::Signal;
    if matches!(
        signal,
        Signal::STOP | Signal::TSTP | Signal::TTIN | Signal::TTOU
    ) {
        return false;
    }
    // (Nobody can hear it, and macOS does not answer for it.)
    if signal == Signal::KILL {
        return true;
    }
    // SAFETY: numbers and pointers, for which zero is a value.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: nothing is changed, and what is told has room in `action`.
    let error = unsafe { libc::sigaction(signal.as_raw(), std::ptr::null(), &raw mut action) };
    error == 0 && matches!(action.sa_sigaction, libc::SIG_DFL | libc::SIG_IGN)
}

/// As libuv: Windows has no signals, but four of them end the program at once.
#[cfg(windows)]
pub(super) fn kill(pid: i32, signal: i32) -> Result<(), i32> {
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::Foundation::{GetLastError, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
        TerminateProcess,
    };
    // libuv's numbers there.
    const ENOSYS: i32 = -4054;
    const EPERM: i32 = -4048;
    const ESRCH: i32 = -4040;
    const UNKNOWN: i32 = -4094;
    if !matches!(signal, 0 | 2 | 3 | 9 | 15) {
        return Err(ENOSYS);
    }
    let pid = match pid {
        0 => std::process::id(),
        pid => u32::try_from(pid).map_err(|_| ESRCH)?,
    };
    let ends = if signal == 0 { 0 } else { PROCESS_TERMINATE };
    // SAFETY: It only takes numbers.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | ends, 0, pid) };
    if handle.is_null() {
        // SAFETY: It takes nothing.
        return Err(match unsafe { GetLastError() } {
            ERROR_INVALID_PARAMETER => ESRCH,
            ERROR_ACCESS_DENIED => EPERM,
            _ => UNKNOWN,
        });
    }
    // SAFETY: It is new, and nobody else has it.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut code = 0;
    // SAFETY: The handle is open, and may be asked.
    let is_known = unsafe { GetExitCodeProcess(handle.as_raw_handle(), &raw mut code) } != 0;
    if !is_known || code != STILL_ACTIVE.cast_unsigned() {
        return Err(ESRCH);
    }
    // SAFETY: The handle is open, and may end it.
    if signal != 0 && unsafe { TerminateProcess(handle.as_raw_handle(), 1) } == 0 {
        return Err(EPERM);
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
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

#[cfg(all(test, unix))]
mod tests {
    use super::{User, user, user_elsewhere};

    #[test]
    fn users_are_the_same_wherever_they_are_found() {
        let of = |User { name, home, shell }: User| [name, home, shell];
        assert_eq!(of(user_elsewhere()), of(user()));
        assert!(user().name.is_some_and(|name| !name.is_empty()));
    }
}
