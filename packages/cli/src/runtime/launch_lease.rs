//! A server that ends once nobody has used it for a while.
//!
//! `bmux drive start --idle-limit` leaves a file `lease` in its private
//! server's runtime directory before starting it: its text is a number of
//! seconds, and each drive command sets its modification time. An ordinary
//! server has no such file. Panes do not inherit it, as they would a variable.

use std::path::{Path, PathBuf};
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, SystemTime};

use bmux_error::{Context as _, Result};
use switchy_async::time::Instant;

const POLL_INTERVAL: Duration = Duration::from_secs(1);

pub(super) struct Lease {
    path: PathBuf,
    limit: Duration,
}

/// The lease of the server with this runtime directory, if it was started with one.
pub(super) fn capture(runtime_dir: &Path) -> Result<Option<Lease>> {
    let path = runtime_dir.join("lease");
    let text = match switchy_fs::sync::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed reading {}", path.display()));
        }
    };
    let seconds = text
        .trim()
        .parse()
        .with_context(|| format!("{} is not a number of seconds", path.display()))?;
    Ok(Some(Lease {
        path,
        limit: Duration::from_secs(seconds),
    }))
}

/// Resolves once the lease has not been renewed for its time; never without one.
///
/// Only changes of the file's time count, measured by this process's own clock: a system
/// clock that is set, or a suspended machine, ends nothing early.
pub(super) async fn expired(lease: Option<Lease>) {
    let Some(Lease { path, limit }) = lease else {
        return std::future::pending().await;
    };
    let renewed = || -> Option<SystemTime> { path.metadata().ok()?.modified().ok() };
    let mut last = renewed();
    let mut since = Instant::now();
    while since.elapsed() < limit {
        switchy_async::time::sleep(POLL_INTERVAL.min(limit)).await;
        let now = renewed();
        if now != last {
            last = now;
            since = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_without_the_file_has_no_lease() {
        let directory =
            bmux_test_tmp::root().join(format!("lease-{}", switchy_uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&directory).unwrap();
        assert!(capture(&directory).unwrap().is_none());
        std::fs::write(directory.join("lease"), "90").unwrap();
        let lease = capture(&directory).unwrap().unwrap();
        assert_eq!(lease.limit, Duration::from_secs(90));
        std::fs::write(directory.join("lease"), "soon").unwrap();
        assert!(capture(&directory).is_err());
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
