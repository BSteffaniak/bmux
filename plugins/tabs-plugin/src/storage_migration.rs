//! One-time filesystem migration. Run only with the previous runtime stopped.
//! Renames preserve every file; interrupted runs resume from the new directory.
use std::path::Path;

pub fn migrate(data_dir: &Path) -> Result<(), String> {
    migrate_inner(data_dir).map_err(|error| format!("tab storage migration failed: {error}"))
}

fn migrate_inner(data_dir: &Path) -> std::io::Result<()> {
    let root = data_dir.join("plugin-storage");
    let old = root.join("bmux.windows");
    let new = root.join("bmux.tabs");
    if exists(&old)? {
        if exists(&new)? {
            return Err(std::io::Error::other(
                "both bmux.windows and bmux.tabs storage exist; stop all runtimes and explicitly reconcile them before restarting",
            ));
        }
        bmux_plugin::filesystem::rename_new(&old, &new)?;
    }
    if !exists(&new)? {
        return Ok(());
    }
    for entry in switchy_fs::sync::read_dir_sorted(&new)? {
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix("windows.")) else {
            continue;
        };
        let destination = new.join(format!("tabs.{suffix}"));
        if exists(&destination)? {
            return Err(std::io::Error::other(format!(
                "conflicting storage files: {} and {}",
                entry.path().display(),
                destination.display()
            )));
        }
        bmux_plugin::filesystem::rename_new(&entry.path(), &destination)?;
    }
    // Each rename was flushed. One that an earlier activation was stopped before flushing needs
    // nothing here, at every start: storing a value flushes the names on the way to it, and a
    // power cut before that brings back the old name, with all files, to be renamed again.
    Ok(())
}

/// Whether `path` exists; an error when that cannot be told, which is never taken for "no".
pub fn exists(path: &Path) -> std::io::Result<bool> {
    match switchy_fs::sync::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_bytes_and_resumes_partial_migration() {
        let root = std::env::temp_dir().join(format!(
            "bmux-tab-migration-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        let old = root.join("plugin-storage/bmux.windows");
        switchy_fs::sync::create_dir_all(&old).unwrap();
        switchy_fs::sync::write(old.join("windows.order.bin"), b"exact original bytes").unwrap();
        switchy_fs::sync::write(old.join("other.bin"), b"other state").unwrap();
        migrate(&root).unwrap();
        let new = root.join("plugin-storage/bmux.tabs");
        assert_eq!(
            switchy_fs::sync::read(new.join("tabs.order.bin")).unwrap(),
            b"exact original bytes"
        );
        assert_eq!(
            switchy_fs::sync::read(new.join("other.bin")).unwrap(),
            b"other state"
        );
        switchy_fs::sync::write(new.join("windows.order.workspace.bin"), b"workspace bytes")
            .unwrap();
        migrate(&root).unwrap();
        migrate(&root).unwrap();
        assert_eq!(
            switchy_fs::sync::read(new.join("tabs.order.workspace.bin")).unwrap(),
            b"workspace bytes"
        );
        switchy_fs::sync::remove_dir_all(root).unwrap();
    }

    #[test]
    fn current_storage_and_empty_installation_activate_repeatedly() {
        let root = std::env::temp_dir().join(format!(
            "bmux-tab-migration-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        migrate(&root).unwrap();
        let new = root.join("plugin-storage/bmux.tabs");
        switchy_fs::sync::create_dir_all(&new).unwrap();
        switchy_fs::sync::write(new.join("tabs.arrangements.v2.bin"), b"canonical state").unwrap();
        migrate(&root).unwrap();
        migrate(&root).unwrap();
        assert_eq!(
            switchy_fs::sync::read(new.join("tabs.arrangements.v2.bin")).unwrap(),
            b"canonical state"
        );
        switchy_fs::sync::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflicting_authorities_fail_without_overwrite() {
        let root = std::env::temp_dir().join(format!(
            "bmux-tab-migration-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        switchy_fs::sync::create_dir_all(root.join("plugin-storage/bmux.windows")).unwrap();
        switchy_fs::sync::create_dir_all(root.join("plugin-storage/bmux.tabs")).unwrap();
        assert!(migrate(&root).unwrap_err().contains("both"));
        switchy_fs::sync::remove_dir_all(root).unwrap();
    }
}
