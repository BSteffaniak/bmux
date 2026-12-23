use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;

use bmux_error::Result;
use bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry;
use bmux_plugin_sdk::rt::signal::{Signal, SignalKind};

use super::StopEvent;

pub(crate) struct StopEvents {
    interrupt: Signal,
    terminate: Signal,
    suspend: Signal,
    hangup: Signal,
}

impl StopEvents {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            interrupt: Signal::new(SignalKind::Interrupt)?,
            terminate: Signal::new(SignalKind::Terminate)?,
            suspend: Signal::new(SignalKind::Suspend)?,
            hangup: Signal::new(SignalKind::Hangup)?,
        })
    }

    pub(crate) async fn recv(&mut self) -> bmux_error::Error {
        switchy_async::select! {
            _ = self.interrupt.recv() => StopEvent::Interrupted.into_error(),
            _ = self.terminate.recv() => StopEvent::Terminated.into_error(),
            _ = self.suspend.recv() => suspension_error(),
            _ = self.hangup.recv() => StopEvent::Disconnected.into_error(),
        }
    }
}

fn suspension_error() -> bmux_error::Error {
    bmux_error::err!("outer terminal suspension unsupported; execution retained; input suspended, no automatic resume")
        .context(crate::interactive_terminal::InteractiveFailureKind::Unsupported)
}

pub(crate) fn executable(path: &std::path::Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn environment_entry(key: std::ffi::OsString, value: std::ffi::OsString) -> EnvironmentEntry {
    EnvironmentEntry {
        key: key.into_vec(),
        value: value.into_vec(),
        encoding: Some("unix-bytes".into()),
    }
}

pub(crate) fn caller_environment() -> Vec<EnvironmentEntry> {
    let mut entries: Vec<_> = std::env::vars_os()
        .map(|(key, value)| environment_entry(key, value))
        .collect();
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    entries
}

/// Let everything else go first: the calling thread, and on Linux what it starts
/// (threads and processes), only take CPU time nobody else wants. Panes, clients
/// and the server's own threads preempt an export at once. Best effort.
pub(crate) fn lower_export_thread_priority() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        // `<linux/ioprio.h>`: the last level of the best-effort class.
        const IOPRIO_LAST_BE: libc::c_int = (2 << 13) | 7;
        // SAFETY: a zeroed `sched_param` is valid (priority 0, the only one
        // `SCHED_IDLE` takes), and it outlives the call it is passed to. The
        // rest takes scalars; `0` is the calling thread.
        unsafe {
            let parameters = core::mem::zeroed::<libc::sched_param>();
            let idle = libc::pthread_setschedparam(
                libc::pthread_self(),
                libc::SCHED_IDLE,
                &raw const parameters,
            );
            if idle != 0 {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
            }
            libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, IOPRIO_LAST_BE);
        }
    }
    #[cfg(target_vendor = "apple")]
    // SAFETY: acts on the calling thread and takes scalars.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

/// Make a process an export starts give way like the export's threads do.
pub(crate) fn prepare_export_child(command: &mut std::process::Command) {
    // Linux children inherit the policy of the thread that starts them.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let _ = command;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpriority` is a bare system call, safe between fork and exec.
        unsafe {
            command.pre_exec(|| {
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                Ok(())
            });
        }
    }
}

/// GPU render nodes that encode through VAAPI, in the system's order. NVIDIA's
/// driver has no VAAPI encoder, so its nodes are left alone.
pub(crate) fn vaapi_devices() -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return Vec::new();
    };
    let mut devices: Vec<_> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("renderD"))
        })
        .map(|entry| entry.path())
        .filter(|device| render_driver(device).is_some_and(|driver| driver != "nvidia"))
        .collect();
    devices.sort();
    devices
}

/// Whether NVENC could exist here: an NVIDIA GPU has NVIDIA's kernel driver, or
/// this is WSL, which shows no PCI devices. Reads directory names in sysfs, so
/// the GPU is not woken or opened. `true` says nothing about its health.
pub(crate) fn nvidia_possible() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    std::path::Path::new("/dev/dxg").exists()
        || std::fs::read_dir("/sys/bus/pci/drivers/nvidia").is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                // Bound devices are named by address, such as `0000:01:00.0`.
                entry.file_name().to_string_lossy().contains(':')
            })
        })
}

/// The kernel driver behind a render node, from sysfs: the device itself is
/// not opened.
pub(crate) fn render_driver(device: &std::path::Path) -> Option<String> {
    let driver = std::path::Path::new("/sys/class/drm")
        .join(device.file_name()?)
        .join("device/driver");
    std::fs::read_link(driver)
        .ok()?
        .file_name()?
        .to_str()
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn suspension_retains_execution_without_automatic_resume() {
        let error = suspension_error();
        assert!(format!("{error:#}").contains("execution retained"));
        assert_eq!(
            crate::interactive_terminal::failure_kind(&error),
            crate::interactive_terminal::InteractiveFailureKind::Unsupported,
        );
    }

    #[test]
    fn environment_preserves_non_utf8_native_bytes() {
        let entry = environment_entry(
            OsString::from_vec(b"KEY\xff".to_vec()),
            OsString::from_vec(b"VALUE\xfe".to_vec()),
        );
        assert_eq!(entry.key, b"KEY\xff");
        assert_eq!(entry.value, b"VALUE\xfe");
        assert_eq!(entry.encoding.as_deref(), Some("unix-bytes"));
    }

    #[test]
    fn caller_environment_is_sorted_by_wire_key() {
        let entries = caller_environment();
        assert!(entries.windows(2).all(|pair| pair[0].key <= pair[1].key));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn export_priority_changes_the_calling_thread_and_what_it_starts_only() {
        // Fields 19 (nice) and 41 (policy) of a stat file, after `(name) `.
        fn policy(stat: &str) -> i32 {
            let fields = stat.rsplit_once(") ").unwrap().1;
            fields.split(' ').nth(41 - 3).unwrap().parse().unwrap()
        }
        let own = || policy(&std::fs::read_to_string("/proc/thread-self/stat").unwrap());
        let before = own();
        let (lowered, child) = switchy_thread::thread::spawn(move || {
            lower_export_thread_priority();
            let output = std::process::Command::new("cat")
                .arg("/proc/self/stat")
                .output()
                .unwrap();
            (own(), policy(&String::from_utf8(output.stdout).unwrap()))
        })
        .join()
        .unwrap();
        assert_eq!((lowered, child), (libc::SCHED_IDLE, libc::SCHED_IDLE));
        assert_eq!(own(), before);
        let process = std::fs::read_to_string("/proc/self/stat").unwrap();
        assert_ne!(policy(&process), libc::SCHED_IDLE);
    }
}
