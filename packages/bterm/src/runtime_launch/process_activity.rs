//! How much processor time another process has used: the evidence that a companion which has
//! not answered yet is still working (hashing its executable, say) and not stuck.
//!
//! One function per operating system. `None` means nothing is known, as for a process that
//! has ended.
use std::time::Duration;

#[cfg(target_os = "linux")]
pub(super) fn cpu_time(pid: u32) -> Option<Duration> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // SAFETY: sysconf only reads a constant of the running system.
    let per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    let ticks = stat_cpu_ticks(&stat)?;
    Some(Duration::from_millis(
        ticks.checked_mul(1000)?.checked_div(per_second)?,
    ))
}

/// User and system time, in clock ticks, from a `/proc/PID/stat` line. The program's name may
/// itself contain spaces and parentheses, so fields count from the last `)`.
#[cfg(target_os = "linux")]
fn stat_cpu_ticks(stat: &str) -> Option<u64> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    user.checked_add(system)
}

#[cfg(target_os = "macos")]
pub(super) fn cpu_time(pid: u32) -> Option<Duration> {
    #[repr(C)]
    #[derive(Default)]
    struct Timebase {
        numerator: u32,
        denominator: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }
    let pid = i32::try_from(pid).ok()?;
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    let mut timebase = Timebase::default();
    // SAFETY: the kernel fills exactly the structure this flavor names, and the timebase; both
    // are writable locals. The zeroed structure is a valid value should it fill less.
    let (usage, known) = unsafe {
        let known = libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, usage.as_mut_ptr().cast())
            == 0
            && mach_timebase_info(&raw mut timebase) == 0;
        (usage.assume_init(), known)
    };
    if !known {
        return None;
    }
    let units = u128::from(usage.ri_user_time) + u128::from(usage.ri_system_time);
    let nanos =
        (units * u128::from(timebase.numerator)).checked_div(u128::from(timebase.denominator))?;
    u64::try_from(nanos).ok().map(Duration::from_nanos)
}

#[cfg(windows)]
pub(super) fn cpu_time(pid: u32) -> Option<Duration> {
    bmux_windows_launch::process::cpu_time(pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) const fn cpu_time(_pid: u32) -> Option<Duration> {
    None
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use super::*;

    #[test]
    fn a_working_process_uses_time_and_an_ended_one_is_unknown() {
        let own = || cpu_time(std::process::id()).unwrap();
        let before = own();
        let deadline = std::time::Instant::now() + bmux_test_support::wait::HANG_GUARD;
        while own() <= before {
            assert!(std::time::Instant::now() < deadline);
        }
        assert_eq!(cpu_time(u32::MAX), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn program_names_do_not_shift_the_fields() {
        let line = "42 (a) R 9 (b)) S 1 2 3 4 5 6 7 8 9 10 700 80 0 0";
        assert_eq!(stat_cpu_ticks(line), Some(780));
        assert_eq!(stat_cpu_ticks("42 (cut) S 1 2"), None);
    }
}
