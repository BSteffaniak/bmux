//! Best-effort OS process and thread scheduling priority helpers.
//!
//! Keeps bmux server and attach client processes responsive under heavy CPU
//! and disk I/O contention without requiring elevated privileges or user
//! configuration. Every operation is best-effort and never fails startup.

use bmux_config::{SchedulingConfig, SchedulingMode};
use bmux_plugin_runtime::run_shared::RunShared;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use switchy_thread::sync::atomic::{AtomicBool, AtomicI8, Ordering};

/// Environment variable that disables automatic Linux `systemd-run --user --scope`
/// daemon wrapping when set to a truthy value (`1`, `true`, `yes`, `on`).
pub const DISABLE_SYSTEMD_SCOPE_ENV: &str = "BMUX_DISABLE_SYSTEMD_SCOPE";

// simulation-safe: one per run
/// Whether interactive scheduling adjustments are active for this process.
static INTERACTIVE_SCHEDULING_ENABLED: RunShared<AtomicBool> =
    RunShared::new(|| AtomicBool::new(true));

// simulation-safe: one per run
/// Configured target Unix nice adjustment (`-20..=0`), applied on Linux.
static CONFIGURED_NICE_ADJUSTMENT: RunShared<AtomicI8> = RunShared::new(|| AtomicI8::new(-10));

/// Linux `ioprio` constants from `<linux/ioprio.h>`.
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
const IOPRIO_WHO_PROCESS: libc::c_int = 1;
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
const IOPRIO_CLASS_BE: libc::c_int = 2;
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
const IOPRIO_CLASS_SHIFT: u32 = 13;
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
const IOPRIO_INTERACTIVE_BE: libc::c_int = IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT;
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
const IOPRIO_BACKGROUND_BE: libc::c_int = (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 7;
/// Background worker thread Unix nice offset (`+5`, always permitted unprivileged).
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
const BACKGROUND_THREAD_NICE: libc::c_int = 5;
/// Thread-name prefix for primary async runtime worker threads (`bmux-rt`).
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
const PRIMARY_RUNTIME_THREAD_PREFIX: &str = "bmux-rt";

/// Apply interactive OS scheduling priority to the current bmux process
/// (server or attach client) according to `config`.
///
/// Best-effort: never returns an error and emits a single `debug!` log entry
/// summarizing what was applied.
pub fn apply_process_interactive_priority(config: &SchedulingConfig) {
    if config.mode == SchedulingMode::OsDefault {
        INTERACTIVE_SCHEDULING_ENABLED
            .get()
            .store(false, Ordering::Relaxed);
        switchy_log::debug!(mode = "os_default", "priority.process_scheduling_skipped");
        return;
    }

    let clamped_nice = config.clamped_nice_adjustment();
    INTERACTIVE_SCHEDULING_ENABLED
        .get()
        .store(true, Ordering::Relaxed);
    CONFIGURED_NICE_ADJUSTMENT
        .get()
        .store(clamped_nice, Ordering::Relaxed);

    platform::apply_process_interactive_priority(clamped_nice);
}

/// Elevate the calling thread to interactive CPU and I/O priority.
///
/// Intended for latency-sensitive threads (input, compositor, IPC dispatch).
/// Best-effort: never fails and respects `SchedulingMode::OsDefault`.
pub fn elevate_current_thread_interactive() {
    if !INTERACTIVE_SCHEDULING_ENABLED.get().load(Ordering::Relaxed) {
        return;
    }
    let target_nice = CONFIGURED_NICE_ADJUSTMENT.get().load(Ordering::Relaxed);
    platform::elevate_current_thread_interactive(target_nice);
}

/// Lower the calling thread to background CPU and I/O priority.
///
/// Intended for non-interactive background tasks (log rotation, recording
/// flushes, snapshot writes). Raising nice to `+5` and setting low best-effort
/// I/O priority always succeeds unprivileged on Linux.
/// Best-effort: never fails and respects `SchedulingMode::OsDefault`.
pub fn lower_current_thread_background() {
    if !INTERACTIVE_SCHEDULING_ENABLED.get().load(Ordering::Relaxed) {
        return;
    }
    platform::lower_current_thread_background();
}

/// Optionally wrap a daemon server command in a Linux `systemd-run --user --scope`
/// unit with elevated CPU/IO weights and memory protection.
///
/// Returns `(program, args)` to execute. On non-Linux platforms, when
/// `config.mode != SchedulingMode::Interactive`, when `!config.systemd_scope`,
/// when `BMUX_DISABLE_SYSTEMD_SCOPE` is truthy, or when no active systemd user
/// session / `systemd-run` binary is detected, returns the original `program`
/// and `args` unchanged.
#[must_use]
pub fn wrap_daemon_command_for_interactive_scope(
    program: &Path,
    args: &[OsString],
    config: &SchedulingConfig,
) -> (OsString, Vec<OsString>) {
    resolve_daemon_scope_command(
        program,
        args,
        config,
        cfg!(all(target_os = "linux", not(feature = "simulator"))),
        switchy_env::var_os(DISABLE_SYSTEMD_SCOPE_ENV).as_deref(),
        switchy_env::var_os("XDG_RUNTIME_DIR").as_deref(),
        switchy_env::var_os("DBUS_SESSION_BUS_ADDRESS").as_deref(),
        switchy_env::var_os("PATH").as_deref(),
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_daemon_scope_command(
    program: &Path,
    args: &[OsString],
    config: &SchedulingConfig,
    is_linux: bool,
    disable_env: Option<&OsStr>,
    xdg_runtime_dir: Option<&OsStr>,
    dbus_session_bus_address: Option<&OsStr>,
    path_env: Option<&OsStr>,
) -> (OsString, Vec<OsString>) {
    let passthrough = || (program.as_os_str().to_os_string(), args.to_vec());

    if !is_linux || config.mode != SchedulingMode::Interactive || !config.systemd_scope {
        return passthrough();
    }

    if is_truthy_env(disable_env) {
        switchy_log::debug!(
            env = DISABLE_SYSTEMD_SCOPE_ENV,
            "priority.systemd_scope_disabled_by_env"
        );
        return passthrough();
    }

    if !has_active_systemd_user_session(xdg_runtime_dir, dbus_session_bus_address) {
        switchy_log::debug!("priority.systemd_scope_unavailable_no_user_session");
        return passthrough();
    }

    let Some(systemd_run) = find_executable_on_path("systemd-run", path_env) else {
        switchy_log::debug!("priority.systemd_scope_unavailable_binary_missing");
        return passthrough();
    };

    let mut wrapped_args = Vec::with_capacity(args.len() + 12);
    wrapped_args.extend([
        OsString::from("--user"),
        OsString::from("--scope"),
        OsString::from("--quiet"),
        OsString::from("--collect"),
        OsString::from("-p"),
        OsString::from("CPUWeight=1000"),
        OsString::from("-p"),
        OsString::from("IOWeight=1000"),
        OsString::from("-p"),
        OsString::from("MemoryLow=64M"),
        OsString::from("--"),
        program.as_os_str().to_os_string(),
    ]);
    wrapped_args.extend(args.iter().cloned());

    switchy_log::debug!(
        systemd_run = %systemd_run.display(),
        "priority.systemd_scope_enabled"
    );
    (systemd_run.into_os_string(), wrapped_args)
}

fn is_truthy_env(value: Option<&OsStr>) -> bool {
    value.and_then(OsStr::to_str).is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn has_active_systemd_user_session(
    xdg_runtime_dir: Option<&OsStr>,
    dbus_session_bus_address: Option<&OsStr>,
) -> bool {
    if let Some(runtime_dir) = xdg_runtime_dir.filter(|dir| !dir.is_empty()) {
        let socket = Path::new(runtime_dir).join("systemd").join("private");
        return switchy_fs::sync::symlink_metadata(socket).is_ok();
    }
    dbus_session_bus_address
        .and_then(OsStr::to_str)
        .is_some_and(|addr| !addr.trim().is_empty())
}

fn find_executable_on_path(binary: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let path_env = path_env?;
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = switchy_fs::sync::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Compute the effective Linux nice target given a requested nice adjustment,
/// the process's current `RLIMIT_NICE` soft limit, and whether the process is
/// running as root (`euid == 0`).
///
/// Per `getrlimit(2)`, `RLIMIT_NICE` allows nice values down to `20 - rlim_cur`
/// (or `-20` when `rlim_cur == rlim_infinity`). When `rlim_cur == 0` and the
/// process is unprivileged, lowering nice below `0` is disallowed, so this
/// returns `None` to avoid needless `EACCES` failures.
#[cfg(any(test, all(target_os = "linux", not(feature = "simulator"))))]
#[must_use]
fn clamp_nice_for_rlimit(
    desired: i8,
    rlim_cur: u64,
    rlim_infinity: u64,
    is_root: bool,
) -> Option<i32> {
    let clamped = i32::from(desired.clamp(
        SchedulingConfig::MIN_NICE_ADJUSTMENT,
        SchedulingConfig::MAX_NICE_ADJUSTMENT,
    ));
    if clamped >= 0 {
        return None;
    }
    if is_root || rlim_cur == rlim_infinity {
        return Some(clamped);
    }
    if rlim_cur == 0 {
        return None;
    }
    let best_allowed = 20_i64
        .saturating_sub(i64::try_from(rlim_cur).unwrap_or(i64::MAX))
        .clamp(-20, 19);
    let best_allowed = i32::try_from(best_allowed).unwrap_or(0);
    if best_allowed >= 0 {
        return None;
    }
    Some(clamped.max(best_allowed))
}

#[cfg(all(target_os = "linux", not(feature = "simulator")))]
mod platform {
    use super::{
        BACKGROUND_THREAD_NICE, IOPRIO_BACKGROUND_BE, IOPRIO_INTERACTIVE_BE, IOPRIO_WHO_PROCESS,
        PRIMARY_RUNTIME_THREAD_PREFIX, clamp_nice_for_rlimit,
    };

    fn query_rlimit_nice() -> Option<(u64, u64)> {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid writable `libc::rlimit` struct.
        let res = unsafe { libc::getrlimit(libc::RLIMIT_NICE, &raw mut limit) };
        if res == 0 {
            #[allow(clippy::useless_conversion)]
            // `rlim_t` is `u64` on 64-bit Linux and `u32` on 32-bit targets.
            let cur = u64::from(limit.rlim_cur);
            #[allow(clippy::useless_conversion)] // `rlim_t` width varies by Linux architecture.
            let inf = u64::from(libc::RLIM_INFINITY);
            Some((cur, inf))
        } else {
            None
        }
    }

    fn is_effective_root() -> bool {
        // SAFETY: `geteuid` has no memory-safety preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    fn try_set_tid_nice(tid: libc::id_t, target: libc::c_int) -> bool {
        // SAFETY: `setpriority` on `PRIO_PROCESS` with a thread id (or `0` for
        // the calling thread) adjusts that thread's nice value on Linux and
        // takes only scalar integer arguments.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, target) == 0 }
    }

    fn try_set_tid_ioprio(tid: libc::c_int, ioprio: libc::c_int) -> bool {
        // SAFETY: `SYS_ioprio_set` takes only scalar integer arguments.
        unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, tid, ioprio) == 0 }
    }

    fn elevate_primary_runtime_workers(target_nice: Option<libc::c_int>) -> usize {
        let Ok(entries) = switchy_fs::sync::read_dir_sorted("/proc/self/task") else {
            return 0;
        };
        let mut updated = 0usize;
        for entry in entries {
            let Some(tid_str) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(tid_i32) = tid_str.parse::<libc::c_int>() else {
                continue;
            };
            let Ok(tid_id) = libc::id_t::try_from(tid_i32) else {
                continue;
            };
            let Ok(comm) = switchy_fs::sync::read_to_string(entry.path().join("comm")) else {
                continue;
            };
            if !comm.trim().starts_with(PRIMARY_RUNTIME_THREAD_PREFIX) {
                continue;
            }
            let nice_ok = target_nice.is_some_and(|nice| try_set_tid_nice(tid_id, nice));
            let ioprio_ok = try_set_tid_ioprio(tid_i32, IOPRIO_INTERACTIVE_BE);
            if nice_ok || ioprio_ok {
                updated += 1;
            }
        }
        updated
    }

    fn apply_interactive_linux(
        scope: &'static str,
        desired_nice: i8,
        include_runtime_workers: bool,
    ) {
        let target_nice = query_rlimit_nice().and_then(|(cur, inf)| {
            clamp_nice_for_rlimit(desired_nice, cur, inf, is_effective_root())
        });
        let applied_nice = target_nice.filter(|&nice| try_set_tid_nice(0, nice));
        let applied_ioprio = try_set_tid_ioprio(0, IOPRIO_INTERACTIVE_BE);
        let runtime_workers_elevated = if include_runtime_workers {
            elevate_primary_runtime_workers(target_nice)
        } else {
            0
        };
        switchy_log::debug!(
            scope,
            desired_nice,
            applied_nice = ?applied_nice,
            ioprio_be0_applied = applied_ioprio,
            runtime_workers_elevated,
            "priority.interactive_applied"
        );
    }

    pub(super) fn apply_process_interactive_priority(desired_nice: i8) {
        apply_interactive_linux("process", desired_nice, true);
    }

    pub(super) fn elevate_current_thread_interactive(desired_nice: i8) {
        apply_interactive_linux("thread", desired_nice, false);
    }

    pub(super) fn lower_current_thread_background() {
        let nice_applied = try_set_tid_nice(0, BACKGROUND_THREAD_NICE);
        let ioprio_applied = try_set_tid_ioprio(0, IOPRIO_BACKGROUND_BE);
        switchy_log::debug!(
            target_nice = BACKGROUND_THREAD_NICE,
            nice_applied,
            ioprio_be7_applied = ioprio_applied,
            "priority.background_thread_applied"
        );
    }
}

#[cfg(all(target_os = "macos", not(feature = "simulator")))]
mod platform {
    fn apply_qos(scope: &'static str, qos: libc::qos_class_t, label: &'static str) {
        // SAFETY: `pthread_set_qos_class_self_np` operates on the calling thread
        // with no memory-safety preconditions.
        let applied = unsafe { libc::pthread_set_qos_class_self_np(qos, 0) == 0 };
        switchy_log::debug!(scope, qos = label, applied, "priority.macos_qos_applied");
    }

    pub(super) fn apply_process_interactive_priority(_desired_nice: i8) {
        apply_qos(
            "process",
            libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
            "user_interactive",
        );
    }

    pub(super) fn elevate_current_thread_interactive(_desired_nice: i8) {
        apply_qos(
            "thread",
            libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
            "user_interactive",
        );
    }

    pub(super) fn lower_current_thread_background() {
        apply_qos("thread", libc::qos_class_t::QOS_CLASS_UTILITY, "utility");
    }
}

#[cfg(all(windows, not(feature = "simulator")))]
mod platform {
    use windows_sys::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetCurrentThread, SetPriorityClass,
        SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST,
    };

    pub(super) fn apply_process_interactive_priority(_desired_nice: i8) {
        // SAFETY: `GetCurrentProcess` and `GetCurrentThread` return valid pseudo-handles
        // for the lifetime of the call.
        let (class_applied, thread_applied) = unsafe {
            let class_ok = SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS) != 0;
            let thread_ok = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) != 0;
            (class_ok, thread_ok)
        };
        switchy_log::debug!(
            class = "above_normal",
            class_applied,
            thread = "highest",
            thread_applied,
            "priority.windows_interactive_applied"
        );
    }

    pub(super) fn elevate_current_thread_interactive(_desired_nice: i8) {
        // SAFETY: `GetCurrentThread` returns a valid pseudo-handle.
        let thread_applied =
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) != 0 };
        switchy_log::debug!(
            thread = "highest",
            thread_applied,
            "priority.windows_thread_interactive_applied"
        );
    }

    pub(super) fn lower_current_thread_background() {
        // SAFETY: `GetCurrentThread` returns a valid pseudo-handle.
        let thread_applied =
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) != 0 };
        switchy_log::debug!(
            thread = "below_normal",
            thread_applied,
            "priority.windows_thread_background_applied"
        );
    }
}

// Simulated processes share the host's, whose priority is not theirs to change.
#[cfg(any(
    feature = "simulator",
    not(any(target_os = "linux", target_os = "macos", windows))
))]
mod platform {
    pub(super) fn apply_process_interactive_priority(_desired_nice: i8) {
        switchy_log::debug!(scope = "process", "priority.unsupported_platform_noop");
    }

    pub(super) fn elevate_current_thread_interactive(_desired_nice: i8) {
        switchy_log::debug!(scope = "thread", "priority.unsupported_platform_noop");
    }

    pub(super) fn lower_current_thread_background() {
        switchy_log::debug!(
            scope = "thread_background",
            "priority.unsupported_platform_noop"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rlimit_nice_clamping_respects_bounds_and_privileges() {
        let inf = u64::MAX;
        // Unprivileged without RLIMIT_NICE cannot go below 0.
        assert_eq!(clamp_nice_for_rlimit(-10, 0, inf, false), None);
        // Root ignores RLIMIT_NICE = 0 and applies clamped target.
        assert_eq!(clamp_nice_for_rlimit(-10, 0, inf, true), Some(-10));
        // Partial RLIMIT_NICE clamps toward 0 (rlim_cur=25 -> best allowed -5).
        assert_eq!(clamp_nice_for_rlimit(-10, 25, inf, false), Some(-5));
        // Sufficient RLIMIT_NICE allows exact desired nice (rlim_cur=35 -> -15, want -10).
        assert_eq!(clamp_nice_for_rlimit(-10, 35, inf, false), Some(-10));
        // RLIMIT_NICE <= 20 allows only non-negative nice, so skip elevation.
        assert_eq!(clamp_nice_for_rlimit(-10, 20, inf, false), None);
        assert_eq!(clamp_nice_for_rlimit(-10, 15, inf, false), None);
        // Unlimited RLIMIT_NICE allows full elevation down to -20.
        assert_eq!(clamp_nice_for_rlimit(-20, inf, inf, false), Some(-20));
        assert_eq!(clamp_nice_for_rlimit(-99, inf, inf, false), Some(-20));
        // Desired nice >= 0 requests no elevation.
        assert_eq!(clamp_nice_for_rlimit(0, 40, inf, true), None);
        assert_eq!(clamp_nice_for_rlimit(10, 40, inf, true), None);
    }

    fn create_fake_systemd_env() -> (
        switchy_fs::standard::temp_dir::TempDir,
        PathBuf,
        PathBuf,
        PathBuf,
    ) {
        let temp = switchy_fs::standard::temp_dir::tempdir().expect("temp dir");
        let bin_dir = temp.path().join("bin");
        let runtime_dir = temp.path().join("runtime");
        std::fs::create_dir_all(&bin_dir).expect("create bin dir");
        std::fs::create_dir_all(runtime_dir.join("systemd")).expect("create systemd dir");
        std::fs::write(runtime_dir.join("systemd").join("private"), b"").expect("socket marker");

        let fake_systemd_run = bin_dir.join("systemd-run");
        std::fs::write(&fake_systemd_run, b"#!/bin/sh\n").expect("write fake systemd-run");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&fake_systemd_run, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake systemd-run");
        }
        (temp, bin_dir, runtime_dir, fake_systemd_run)
    }

    #[test]
    fn systemd_scope_wrapper_wraps_when_session_and_binary_exist() {
        let (_temp, bin_dir, runtime_dir, fake_systemd_run) = create_fake_systemd_env();
        let program = Path::new("/usr/local/bin/bmux");
        let args = vec![
            OsString::from("server"),
            OsString::from("start"),
            OsString::from("--foreground-internal"),
        ];
        let config = SchedulingConfig::default();

        let (wrapped_prog, wrapped_args) = resolve_daemon_scope_command(
            program,
            &args,
            &config,
            true,
            None,
            Some(runtime_dir.as_os_str()),
            None,
            Some(bin_dir.as_os_str()),
        );
        assert_eq!(wrapped_prog, fake_systemd_run.as_os_str());
        assert_eq!(
            wrapped_args,
            vec![
                OsString::from("--user"),
                OsString::from("--scope"),
                OsString::from("--quiet"),
                OsString::from("--collect"),
                OsString::from("-p"),
                OsString::from("CPUWeight=1000"),
                OsString::from("-p"),
                OsString::from("IOWeight=1000"),
                OsString::from("-p"),
                OsString::from("MemoryLow=64M"),
                OsString::from("--"),
                OsString::from("/usr/local/bin/bmux"),
                OsString::from("server"),
                OsString::from("start"),
                OsString::from("--foreground-internal"),
            ]
        );
    }

    #[test]
    fn systemd_scope_wrapper_falls_back_when_disabled_or_unavailable() {
        let (temp, bin_dir, runtime_dir, _fake_systemd_run) = create_fake_systemd_env();
        let program = Path::new("/usr/local/bin/bmux");
        let args = vec![
            OsString::from("server"),
            OsString::from("start"),
            OsString::from("--foreground-internal"),
        ];
        let config = SchedulingConfig::default();
        let empty_dir = temp.path().join("empty");
        std::fs::create_dir_all(&empty_dir).expect("create empty dir");

        let cases = [
            // Disabled by env var.
            (
                &config,
                true,
                Some(OsStr::new("1")),
                Some(runtime_dir.as_os_str()),
                None,
                Some(bin_dir.as_os_str()),
            ),
            // Non-Linux.
            (
                &config,
                false,
                None,
                Some(runtime_dir.as_os_str()),
                None,
                Some(bin_dir.as_os_str()),
            ),
            // Missing systemd user socket (even if DBUS is set).
            (
                &config,
                true,
                None,
                Some(empty_dir.as_os_str()),
                Some(OsStr::new("unix:path=/run/user/1000/bus")),
                Some(bin_dir.as_os_str()),
            ),
            // Missing systemd-run binary on PATH.
            (
                &config,
                true,
                None,
                Some(runtime_dir.as_os_str()),
                None,
                Some(empty_dir.as_os_str()),
            ),
        ];

        for (cfg, is_linux, disable_env, xdg, dbus, path_env) in cases {
            let (prog, out_args) = resolve_daemon_scope_command(
                program,
                &args,
                cfg,
                is_linux,
                disable_env,
                xdg,
                dbus,
                path_env,
            );
            assert_eq!(prog, program.as_os_str());
            assert_eq!(out_args, args);
        }

        for cfg in [
            SchedulingConfig {
                mode: SchedulingMode::OsDefault,
                ..SchedulingConfig::default()
            },
            SchedulingConfig {
                systemd_scope: false,
                ..SchedulingConfig::default()
            },
        ] {
            let (prog, out_args) = resolve_daemon_scope_command(
                program,
                &args,
                &cfg,
                true,
                None,
                Some(runtime_dir.as_os_str()),
                None,
                Some(bin_dir.as_os_str()),
            );
            assert_eq!(prog, program.as_os_str());
            assert_eq!(out_args, args);
        }
    }

    static TEST_PRIORITY_LOCK: switchy_thread::sync::Mutex<()> =
        switchy_thread::sync::Mutex::new(());

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_thread_priority_helpers_adjust_nice_and_ioprio_unprivileged() {
        let _guard = TEST_PRIORITY_LOCK.lock().expect("priority test lock");
        // Run in isolated worker threads so the test runner thread's own nice
        // and ioprio are never altered.
        let background_handle = switchy_thread::thread::spawn(|| {
            INTERACTIVE_SCHEDULING_ENABLED
                .get()
                .store(true, Ordering::Relaxed);
            lower_current_thread_background();
            // SAFETY: `getpriority` on calling thread has no memory-safety preconditions.
            let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
            // SAFETY: `SYS_ioprio_get` takes scalar integer arguments only.
            let ioprio = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, 0) };
            (nice, ioprio)
        });
        let (nice, ioprio) = background_handle.join().expect("background thread joined");
        assert!(
            nice >= BACKGROUND_THREAD_NICE,
            "expected background thread nice >= {BACKGROUND_THREAD_NICE}, got {nice}"
        );
        if ioprio >= 0 {
            assert_eq!(
                ioprio,
                libc::c_long::from(IOPRIO_BACKGROUND_BE),
                "expected background thread ioprio BE:7"
            );
        }

        let interactive_handle = switchy_thread::thread::spawn(|| {
            INTERACTIVE_SCHEDULING_ENABLED
                .get()
                .store(true, Ordering::Relaxed);
            elevate_current_thread_interactive();
            // SAFETY: `SYS_ioprio_get` takes scalar integer arguments only.
            unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, 0) }
        });
        let interactive_ioprio = interactive_handle
            .join()
            .expect("interactive thread joined");
        if interactive_ioprio >= 0 {
            assert_eq!(
                interactive_ioprio,
                libc::c_long::from(IOPRIO_INTERACTIVE_BE),
                "expected interactive thread ioprio BE:0"
            );
        }
    }

    #[test]
    fn apply_process_interactive_priority_never_panics_for_either_mode() {
        let _guard = TEST_PRIORITY_LOCK.lock().expect("priority test lock");
        let handle = switchy_thread::thread::spawn(|| {
            apply_process_interactive_priority(&SchedulingConfig {
                mode: SchedulingMode::OsDefault,
                ..SchedulingConfig::default()
            });
            assert!(!INTERACTIVE_SCHEDULING_ENABLED.get().load(Ordering::Relaxed));

            apply_process_interactive_priority(&SchedulingConfig::default());
            assert!(INTERACTIVE_SCHEDULING_ENABLED.get().load(Ordering::Relaxed));
        });
        handle.join().expect("priority apply thread joined");
    }
}
