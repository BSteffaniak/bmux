use bmux_error::{Context, Result};
use std::{io, path::Path};
use switchy_fs::sync::{self as fs, File, OpenOptions, Permissions};

pub(crate) fn create_private_directory(path: &Path) -> io::Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    // Private from the start: nobody else can open it before its mode is set.
    fs::Dir::open(fs::canonicalize(parent)?)?.create_dir_at(name, 0o700)
}
pub(crate) fn private_directory(path: &Path) -> io::Result<()> {
    bmux_plugin::filesystem::create_dir_all_durable(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o700))
}
pub(crate) fn create_new(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .nofollow(true)
        .open(path)
}
/// Open the file a user named for writing, readable by them alone. It may be
/// something else than a file, such as `/dev/stdout`.
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    if file.metadata()?.is_file() {
        // It may have been there before.
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.set_len(0)?;
    }
    Ok(file)
}
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    fs::sync_directory(path)
}
pub(crate) fn publish(source: &Path, target: &Path) -> io::Result<()> {
    fs::rename(source, target)?;
    sync_directory(
        target
            .parent()
            .ok_or_else(|| io::Error::other("missing parent"))?,
    )
}
pub(crate) fn publish_noreplace(source: &Path, target: &Path) -> Result<()> {
    let target_parent = target
        .parent()
        .context("publication target has no parent")?;
    // Both paths point into the caller-owned export parent. The kernel
    // atomically rejects any competing destination, including empty dirs.
    fs::rename_noreplace(source, target).context("publishing artifacts without replacement")?;
    sync_directory(target_parent).context("syncing no-replace publication parent")
}

pub(crate) fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .nofollow(true)
        .open(path)
}
