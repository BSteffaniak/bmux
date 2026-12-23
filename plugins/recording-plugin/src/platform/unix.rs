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

/// Unix has no console window to keep a child from opening.
pub(crate) const fn prepare_export_child(_command: &mut std::process::Command) {}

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
}
