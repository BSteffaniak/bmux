//! Which clipboard this process uses.

#[cfg(target_os = "linux")]
use crate::ClipboardDisplays;

/// Which machine this is, by its last start: two processes with the same answer run on one.
/// `None` when that cannot be told.
#[cfg(target_os = "linux")]
#[must_use]
pub fn machine() -> Option<String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(boot.trim().to_owned())
}
#[cfg(target_os = "macos")]
pub use super::boot_session as machine;
/// Which machine this is, which cannot be told here.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[must_use]
pub const fn machine() -> Option<String> {
    None
}

/// Which of its machine's desktops this process uses the clipboard of: two processes with the
/// same answer share one. `None` when that cannot be told.
#[cfg(target_os = "linux")]
#[must_use]
pub fn desktop() -> Option<String> {
    linux_desktop(&ClipboardDisplays::detect())
}
/// Which desktop's clipboard this process uses, which cannot be told here.
#[cfg(not(target_os = "linux"))]
#[must_use]
pub const fn desktop() -> Option<String> {
    None
}

/// The socket of the display, by its identity on this machine. Names are not enough:
/// a container has its own.
#[cfg(target_os = "linux")]
fn linux_desktop(displays: &ClipboardDisplays) -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    use std::path::{Path, PathBuf};

    use switchy_env::var_os;

    let socket = if let Some(wayland) = &displays.wayland {
        // An absolute name stands for itself.
        Path::new(&var_os("XDG_RUNTIME_DIR").unwrap_or_default()).join(wayland)
    } else {
        let display = var_os("DISPLAY")?.into_string().ok()?;
        let number: String = display
            .strip_prefix(':')?
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        PathBuf::from(format!("/tmp/.X11-unix/X{number}"))
    };
    let socket = std::fs::metadata(socket).ok()?;
    Some(format!("{}:{}", socket.dev(), socket.ino()))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_is_known_by_its_socket_not_its_name() {
        let root = bmux_test_support_root();
        let named = |name: &str| ClipboardDisplays {
            wayland: Some(root.join(name).into_os_string()),
            x11: false,
        };
        let _one = std::os::unix::net::UnixListener::bind(root.join("a")).unwrap();
        let _other = std::os::unix::net::UnixListener::bind(root.join("b")).unwrap();
        std::os::unix::fs::symlink("a", root.join("c")).unwrap();
        let desktop = linux_desktop(&named("a"));
        assert!(desktop.is_some());
        assert_eq!(desktop, linux_desktop(&named("c")));
        assert_ne!(desktop, linux_desktop(&named("b")));
        assert_eq!(linux_desktop(&named("missing")), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn bmux_test_support_root() -> std::path::PathBuf {
        // Short: a socket's path has a limit.
        let root = std::env::temp_dir().join(format!("bmux-desktop-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }
}
