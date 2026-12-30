//! What this process has used so far, for `process.resourceUsage` and `process.cpuUsage`.

/// Times in microseconds, memory in kilobytes, and counts. What a system does not count is 0.
#[derive(Debug, Default, Clone, Copy)]
pub struct Usage {
    pub user: u64,
    pub system: u64,
    /// The most memory it had.
    pub memory: u64,
    pub minor_faults: u64,
    pub major_faults: u64,
    pub swaps: u64,
    pub reads: u64,
    pub writes: u64,
    pub sent: u64,
    pub received: u64,
    pub signals: u64,
    pub voluntary_switches: u64,
    pub involuntary_switches: u64,
}

#[cfg(unix)]
fn ask(who: libc::c_int) -> Usage {
    // SAFETY: numbers only, for which zero is a value.
    let mut told: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `told` is ours, and nothing goes on after the call.
    if unsafe { libc::getrusage(who, &raw mut told) } != 0 {
        return Usage::default();
    }
    let count = |number: libc::c_long| u64::try_from(number).unwrap_or(0);
    #[allow(clippy::useless_conversion)] // Not all systems have the same types.
    let time = |time: libc::timeval| {
        let seconds = u64::try_from(i64::from(time.tv_sec)).unwrap_or(0);
        seconds * 1_000_000 + u64::try_from(i64::from(time.tv_usec)).unwrap_or(0)
    };
    // macOS counts bytes.
    let unit = if cfg!(target_vendor = "apple") {
        1024
    } else {
        1
    };
    Usage {
        user: time(told.ru_utime),
        system: time(told.ru_stime),
        memory: count(told.ru_maxrss) / unit,
        minor_faults: count(told.ru_minflt),
        major_faults: count(told.ru_majflt),
        swaps: count(told.ru_nswap),
        reads: count(told.ru_inblock),
        writes: count(told.ru_oublock),
        sent: count(told.ru_msgsnd),
        received: count(told.ru_msgrcv),
        signals: count(told.ru_nsignals),
        voluntary_switches: count(told.ru_nvcsw),
        involuntary_switches: count(told.ru_nivcsw),
    }
}

/// Of the whole process.
#[cfg(unix)]
pub fn usage() -> Usage {
    ask(libc::RUSAGE_SELF)
}

/// The processor time of this thread, for itself and in the system.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn thread_times() -> [u64; 2] {
    let used = ask(libc::RUSAGE_THREAD);
    [used.user, used.system]
}

/// The same; these systems tell only the sum in a simple way.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
pub fn thread_times() -> [u64; 2] {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    let seconds = u64::try_from(time.tv_sec).unwrap_or(0);
    let micros = u64::try_from(time.tv_nsec / 1000).unwrap_or(0);
    [seconds * 1_000_000 + micros, 0]
}

#[cfg(windows)]
mod of_windows {
    use windows_sys::Win32::Foundation::{FILETIME, HANDLE};
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, GetProcessIoCounters, GetProcessTimes, GetThreadTimes,
        IO_COUNTERS,
    };

    use super::Usage;

    type Ask = unsafe extern "system" fn(
        HANDLE,
        *mut FILETIME,
        *mut FILETIME,
        *mut FILETIME,
        *mut FILETIME,
    ) -> i32;

    /// Windows counts in tenths of a microsecond.
    fn times(ask: Ask, of: HANDLE) -> [u64; 2] {
        let mut all = [FILETIME::default(); 4];
        let [made, ended, system, user] = &mut all;
        // SAFETY: `of` is this process or thread, the four are ours, and nothing goes on after
        // the call. If it fails they stay 0.
        unsafe { ask(of, made, ended, system, user) };
        let micros = |time: FILETIME| {
            ((u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)) / 10
        };
        [micros(all[3]), micros(all[2])]
    }

    pub fn thread_times() -> [u64; 2] {
        // SAFETY: it only gives a number that stands for this thread.
        times(GetThreadTimes, unsafe { GetCurrentThread() })
    }

    pub fn usage() -> Usage {
        // SAFETY: it only gives a number that stands for this process.
        let process = unsafe { GetCurrentProcess() };
        let [user, system] = times(GetProcessTimes, process);
        let mut memory = PROCESS_MEMORY_COUNTERS::default();
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS>()).unwrap_or(0);
        // SAFETY: the counters are ours and as long as `size` says.
        unsafe { K32GetProcessMemoryInfo(process, &raw mut memory, size) };
        let mut files = IO_COUNTERS::default();
        // SAFETY: the counters are ours.
        unsafe { GetProcessIoCounters(process, &raw mut files) };
        Usage {
            user,
            system,
            memory: memory.PeakWorkingSetSize as u64 / 1024,
            // As Node: it does not tell which of them read a disk.
            major_faults: u64::from(memory.PageFaultCount),
            reads: files.ReadOperationCount,
            writes: files.WriteOperationCount,
            ..Usage::default()
        }
    }
}
#[cfg(windows)]
pub use of_windows::{thread_times, usage};

/// The version of the C library of GNU that this program runs with; `None` with others.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(clippy::unnecessary_wraps)] // Other systems have none.
pub fn libc_version() -> Option<String> {
    // SAFETY: it gives a string that ends with a zero and is there as long as the program.
    let version = unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) };
    Some(version.to_string_lossy().into_owned())
}

/// The same.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub const fn libc_version() -> Option<String> {
    None
}

/// The files of shared libraries this program has loaded; `None` where that is not known.
#[allow(clippy::disallowed_methods)] // This is the way to it.
pub fn shared_objects() -> Option<Vec<String>> {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return None;
    }
    let text = std::fs::read_to_string("/proc/self/maps").ok()?;
    let own = std::fs::read_link("/proc/self/exe").ok();
    let mut found: Vec<String> = Vec::new();
    for line in text.lines() {
        // `from-to rights offset device inode path`, where the path may have blanks.
        let mut rest = line;
        let mut rights = "";
        for at in 0..5 {
            let (field, after) = rest.trim_start().split_once(' ').unwrap_or((rest, ""));
            if at == 1 {
                rights = field;
            }
            rest = after;
        }
        let path = rest.trim_start();
        let is_new = !found.iter().any(|known| known == path);
        let is_own = own.as_deref().is_some_and(|own| own.as_os_str() == path);
        if rights.contains('x') && path.starts_with('/') && is_new && !is_own {
            found.push(path.to_string());
        }
    }
    Some(found)
}
