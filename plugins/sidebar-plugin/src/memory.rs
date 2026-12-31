//! The files the sidebar remembers things in between starts.

use std::{io, path::Path};

use switchy_uuid::Uuid;

/// Make `text` all that `file` says. It is replaced whole: who reads it meanwhile never sees a
/// part of it.
pub fn write(file: &Path, text: &str) -> io::Result<()> {
    if let Some(parent) = file.parent() {
        switchy_fs::sync::create_dir_all(parent)?;
    }
    let temporary = file.with_extension(format!("{}.tmp", Uuid::new_v4()));
    switchy_fs::sync::write(&temporary, text)?;
    switchy_fs::sync::rename(&temporary, file)
}
