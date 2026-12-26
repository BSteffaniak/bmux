//! Where a host keeps what plugins store: one file for each plugin's key.

use std::collections::BTreeSet;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use bmux_plugin_runtime::run_shared::RunShared;
use switchy_fs::sync::File;
use switchy_thread::sync::{Mutex, PoisonError};

/// The directories this process made durable: once each, as that flushes every ancestor.
// simulation-safe: one per run
static DURABLE: RunShared<Mutex<BTreeSet<PathBuf>>> =
    RunShared::new(|| Mutex::new(BTreeSet::new()));

/// The file of `plugin_id`'s `key`, on the installation whose data directory is `data_dir`.
#[must_use]
pub fn path(data_dir: &Path, plugin_id: &str, key: &str) -> PathBuf {
    data_dir
        .join("plugin-storage")
        .join(plugin_id)
        .join(format!("{key}.bin"))
}

/// The value stored in `path`, or `None` when there is none.
///
/// # Errors
/// Returns errors reading it, and refuses one larger than a plugin call can carry.
pub fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take((bmux_plugin_sdk::abi::MAX_BUFFER_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > bmux_plugin_sdk::abi::MAX_BUFFER_BYTES {
        return Err(io::Error::other("stored value exceeds transport bound"));
    }
    Ok(Some(bytes))
}

/// Store `value` in `path`: afterwards a crash or a power cut leaves it there.
///
/// # Errors
/// Returns errors creating the directory or writing the file, and refuses a value too large for
/// [`read`]; the previous value then remains.
pub fn write(path: &Path, value: &[u8]) -> io::Result<()> {
    if value.len() > bmux_plugin_sdk::abi::MAX_BUFFER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "value exceeds transport bound",
        ));
    }
    if let Some(parent) = path.parent() {
        prepare(parent)?;
    }
    crate::filesystem::replace(path, value)
}

/// Make `directory`, durably: lost in a power cut, it would take every value in it along.
fn prepare(directory: &Path) -> io::Result<()> {
    let durable = |known: &Mutex<BTreeSet<PathBuf>>| {
        known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(directory)
    };
    if DURABLE.with(durable) && switchy_fs::exists(directory) {
        return Ok(());
    }
    crate::filesystem::create_dir_all_durable(directory)?;
    DURABLE.with(|known| {
        known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(directory.to_path_buf());
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_sdk::abi::MAX_BUFFER_BYTES;

    #[test]
    fn a_value_too_large_to_read_back_is_refused_and_the_previous_one_stays() {
        let data = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = path(data.path(), "plugin", "key");
        let largest = vec![7; MAX_BUFFER_BYTES];
        write(&path, &largest).unwrap();
        let error = write(&path, &vec![8; MAX_BUFFER_BYTES + 1]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(read(&path).unwrap(), Some(largest));
    }
}
