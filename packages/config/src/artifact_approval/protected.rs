//! Opening the approval document through the operating system, with every owner and permission on
//! the way to it checked.

use super::{APPROVAL_FILE, ArtifactApprovalError, invalid};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

pub(super) fn open_protected(root: &Path) -> Result<File, ArtifactApprovalError> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::{ffi::OsStrExt, fs::MetadataExt},
        },
        path::Component,
    };
    fn check(file: &File, path: &Path, directory: bool) -> Result<(), ArtifactApprovalError> {
        const STICKY_BIT: u32 = 0o1000;
        let metadata = file.metadata()?;
        // SAFETY: geteuid takes no arguments and has no memory preconditions.
        let uid = unsafe { libc::geteuid() };
        let trusted_owner = metadata.uid() == uid || metadata.uid() == 0;
        let sticky_ancestor = directory && metadata.mode() & STICKY_BIT != 0;
        if !trusted_owner
            || (!sticky_ancestor && metadata.mode() & 0o022 != 0)
            || (directory && !metadata.is_dir())
            || (!directory && !metadata.is_file())
        {
            return Err(invalid(&format!(
                "{} (mode {:04o}): path must be owned by current user/root and not writable by other users",
                path.display(),
                metadata.mode() & 0o7777
            )));
        }
        Ok(())
    }
    if !root.is_absolute() {
        return Err(invalid("host configuration directory must be absolute"));
    }
    let mut directory = File::open("/")?;
    check(&directory, Path::new("/"), true)?;
    let mut path = PathBuf::from("/");
    let mut components = root.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            if matches!(component, Component::RootDir) {
                continue;
            }
            return Err(invalid(
                "host configuration directory must have normalized components",
            ));
        };
        let name = CString::new(name.as_bytes()).map_err(|_| invalid("NUL in config path"))?;
        directory = open_config_component(&directory, &path, &name, components.peek().is_none())?;
        path.push(component.as_os_str());
        check(&directory, &path, true)?;
    }
    // Final authority directory cannot rely on sticky-directory protection.
    let mode = directory.metadata()?.mode();
    if mode & 0o022 != 0 {
        return Err(invalid(&format!(
            "host configuration directory {} (mode {:04o}) is writable by other users",
            root.display(),
            mode & 0o7777
        )));
    }
    let name = CString::new(APPROVAL_FILE).map_err(|_| invalid("invalid approval filename"))?;
    // SAFETY: directory is live, name is NUL-terminated; no symlink is followed.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: successful openat returned a new uniquely owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    check(&file, &path.join(APPROVAL_FILE), false)?;
    Ok(file)
}
/// Match IPC's `SystemAncestors` rule: only root-owned links before the final
/// directory may be followed, and only beneath a protected directory handle.
fn open_config_component(
    parent: &File,
    parent_path: &Path,
    name: &std::ffi::CStr,
    last: bool,
) -> Result<File, ArtifactApprovalError> {
    use std::os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    };
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: parent is live, name is terminated, and stat is writable storage.
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } < 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: fstatat initialized stat on success.
    let stat = unsafe { stat.assume_init() };
    let system_alias = !last && stat.st_uid == 0 && stat.st_mode & libc::S_IFMT == libc::S_IFLNK;
    let parent_mode = parent.metadata()?.mode();
    if system_alias && parent_mode & 0o022 != 0 {
        return Err(invalid(&format!(
            "system alias parent {} (mode {:04o}) is writable by other users",
            parent_path.display(),
            parent_mode & 0o7777
        )));
    }
    let flags = libc::O_RDONLY
        | libc::O_DIRECTORY
        | libc::O_CLOEXEC
        | if system_alias { 0 } else { libc::O_NOFOLLOW };
    // SAFETY: parent/name are valid; only a trusted system ancestor may be followed.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: openat returned a uniquely owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}
