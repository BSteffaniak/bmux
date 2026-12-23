use std::os::windows::ffi::OsStrExt;

use bmux_error::Result;
use bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry;
use bmux_plugin_sdk::rt::signal::{Signal, SignalKind};

use super::StopEvent;

pub(crate) struct StopEvents {
    interrupt: Signal,
    terminate: Signal,
    close: Signal,
    logoff: Signal,
    shutdown: Signal,
}

impl StopEvents {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            interrupt: Signal::new(SignalKind::Interrupt)?,
            terminate: Signal::new(SignalKind::Terminate)?,
            close: Signal::new(SignalKind::Hangup)?,
            logoff: Signal::new(SignalKind::Logoff)?,
            shutdown: Signal::new(SignalKind::Shutdown)?,
        })
    }

    pub(crate) async fn recv(&mut self) -> bmux_error::Error {
        let event = switchy_async::select! {
            _ = self.interrupt.recv() => StopEvent::Interrupted,
            _ = self.terminate.recv() => StopEvent::Terminated,
            _ = self.close.recv() => StopEvent::Disconnected,
            _ = self.logoff.recv() => StopEvent::Disconnected,
            _ = self.shutdown.recv() => StopEvent::Disconnected,
        };
        event.into_error()
    }
}

pub(crate) fn executable(path: &std::path::Path) -> bool {
    path.is_file()
}

fn environment_entry(key: &std::ffi::OsStr, value: &std::ffi::OsStr) -> EnvironmentEntry {
    EnvironmentEntry {
        key: key.encode_wide().flat_map(u16::to_le_bytes).collect(),
        value: value.encode_wide().flat_map(u16::to_le_bytes).collect(),
        encoding: Some("windows-utf16le".into()),
    }
}

pub(crate) fn caller_environment() -> Vec<EnvironmentEntry> {
    let mut entries: Vec<_> = std::env::vars_os()
        .map(|(key, value)| environment_entry(&key, &value))
        .collect();
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    entries
}

/// Let everything else go first: the calling thread runs below the others.
/// Best effort.
pub(crate) fn lower_export_thread_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
    };
    // SAFETY: the pseudo-handle of the calling thread is always valid.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
}

/// Make a process an export starts give way like the export's threads do, and
/// open no console window.
pub(crate) fn prepare_export_child(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, IDLE_PRIORITY_CLASS};
    command.creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS);
}

/// Whether NVENC could exist here; ffmpeg finds out.
pub(crate) const fn nvidia_possible() -> bool {
    true
}

/// VAAPI is a Linux interface.
pub(crate) const fn vaapi_devices() -> Vec<std::path::PathBuf> {
    Vec::new()
}

/// Render nodes are a Linux interface.
pub(crate) const fn render_driver(_device: &std::path::Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[test]
    fn environment_preserves_utf16_including_unpaired_surrogates() {
        let key = OsString::from_wide(&[0x004b, 0xd800]);
        let value = OsString::from_wide(&[0x00e9, 0xd83d, 0xde42, 0xdc00]);
        let entry = environment_entry(&key, &value);
        assert_eq!(entry.key, [0x4b, 0x00, 0x00, 0xd8]);
        assert_eq!(
            entry.value,
            [0xe9, 0x00, 0x3d, 0xd8, 0x42, 0xde, 0x00, 0xdc]
        );
        assert_eq!(entry.encoding.as_deref(), Some("windows-utf16le"));
    }
}
