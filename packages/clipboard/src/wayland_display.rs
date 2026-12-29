//! Finding the desktop of a login that does not name it.

use std::ffi::OsString;
use std::path::Path;

/// The only Wayland display there is in `runtime_dir`, the current user's own.
#[cfg(unix)]
pub fn unique_wayland_display(runtime_dir: &Path) -> Option<OsString> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    let owner = std::fs::metadata(runtime_dir).ok()?.uid();
    let mut display = None;
    for entry in std::fs::read_dir(runtime_dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix("wayland-")) else {
            continue;
        };
        if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let metadata = std::fs::symlink_metadata(entry.path()).ok()?;
        if metadata.file_type().is_socket() && metadata.uid() == owner {
            // Ambiguity must not silently send clipboard contents to another desktop.
            if display.is_some() {
                return None;
            }
            display = Some(name);
        }
    }
    display
}

/// Only Unix systems have them.
#[cfg(not(unix))]
pub const fn unique_wayland_display(_runtime_dir: &Path) -> Option<OsString> {
    None
}
