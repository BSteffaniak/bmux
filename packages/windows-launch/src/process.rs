//! What another process has done so far.
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// The processor time the process `pid` has used, in user and system mode together. `None`
/// if there is no such process or it may not be asked.
#[must_use]
pub fn cpu_time(pid: u32) -> Option<Duration> {
    // SAFETY: plain values; the result is checked below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    // SAFETY: OpenProcess returned a handle owned here.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let [mut created, mut ended, mut system, mut user] = [FILETIME::default(); 4];
    // SAFETY: the handle is open and all four outputs are writable.
    let known = unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &raw mut created,
            &raw mut ended,
            &raw mut system,
            &raw mut user,
        )
    };
    if known == 0 {
        return None;
    }
    // In units of 100 ns.
    let units =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    let used = units(system).checked_add(units(user))?;
    Some(Duration::from_nanos(used.checked_mul(100)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_working_process_uses_time_and_an_unknown_one_is_unknown() {
        let own = || cpu_time(std::process::id()).unwrap();
        let before = own();
        let started = std::time::Instant::now();
        while own() <= before {
            assert!(started.elapsed() < Duration::from_secs(60));
        }
        // Process ids are multiples of four.
        assert_eq!(cpu_time(u32::MAX), None);
    }
}
