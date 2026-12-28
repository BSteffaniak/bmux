//! Whose configuration documents above the working directory are, asked of the operating system.

/// Whether a discovered ancestor document can only have been written by the
/// current user or root. Any other document is skipped (with a warning): a
/// `bmux.toml` another local user planted above the working directory must
/// not configure this user's panes.
///
/// The file and its directory must be owned by the effective user or root and
/// not writable by other users. A sticky directory (`/tmp`, a shared volume
/// root) stays acceptable: others can create files there but not replace one
/// this user owns. Group write is accepted only for the user's own primary
/// group, which is private under the common user-private-group layout.
pub fn ancestor_document_is_trusted(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: geteuid and getegid have no preconditions and cannot fail.
    let (user, group) = unsafe { (libc::geteuid(), libc::getegid()) };
    let protected = |metadata: &std::fs::Metadata, sticky_ok: bool| {
        let mode = metadata.mode();
        let owner = metadata.uid() == user || metadata.uid() == 0;
        let sticky = sticky_ok && mode & 0o1000 != 0;
        let group_ok = mode & 0o020 == 0 || metadata.gid() == group || sticky;
        let other_ok = mode & 0o002 == 0 || sticky;
        owner && group_ok && other_ok
    };
    let trusted = std::fs::symlink_metadata(path)
        .is_ok_and(|link| link.uid() == user || link.uid() == 0)
        && std::fs::metadata(path).is_ok_and(|file| protected(&file, false))
        && path
            .parent()
            .and_then(|parent| std::fs::metadata(parent).ok())
            .is_some_and(|parent| protected(&parent, true));
    if !trusted {
        switchy_log::warn!(
            path = %path.display(),
            "ignoring local configuration not owned by this user or writable by others",
        );
    }
    trusted
}
