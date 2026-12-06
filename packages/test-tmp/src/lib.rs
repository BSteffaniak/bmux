//! Where bmux tests create their temporary directories.
//!
//! Fixtures that start servers keep Unix socket paths short (macOS allows 103 bytes),
//! so they cannot use the platform temporary directory (`/var/folders/...` on macOS)
//! and once wrote straight to `/tmp`. Their trees are not small: a fixture server
//! retains a copy of the bmux executable for nested shells (over a gigabyte for a debug
//! build), hard-linked only when it shares a file system with the run's executable
//! digest cache. `BMUX_TEST_TMP_ROOT` moves all of it, together with nextest's
//! per-test `TMPDIR` (see `scripts/nextest-test-tmpdir.sh`), to another short root
//! when `/tmp`'s volume cannot hold a full run.
//!
//! Every test fixture creating a directory outside its own `TMPDIR`-relative
//! temporary files goes through [`root`]; `packages/cli/tests/test_tmp_guardrail.rs`
//! rejects test code that names `/tmp` or calls `std::env::temp_dir()` itself.
use std::path::PathBuf;

/// The variable naming the root: an absolute, short directory (a socket fixture adds
/// up to about 80 bytes below it).
pub const ROOT_ENV: &str = "BMUX_TEST_TMP_ROOT";

/// The directory tests create their private fixture directories in, canonical (no
/// symbolic links: `/tmp` is one on macOS): `BMUX_TEST_TMP_ROOT` when it is set
/// (created if missing), otherwise `/tmp` on Unix and the platform temporary directory
/// elsewhere.
///
/// # Panics
/// When `BMUX_TEST_TMP_ROOT` is not an absolute path, or the root cannot be created
/// or resolved.
#[must_use]
pub fn root() -> PathBuf {
    let root = match std::env::var_os(ROOT_ENV).filter(|root| !root.is_empty()) {
        Some(root) => {
            let root = PathBuf::from(root);
            assert!(
                root.is_absolute(),
                "{ROOT_ENV} must be an absolute path, not {}",
                root.display()
            );
            std::fs::create_dir_all(&root)
                .unwrap_or_else(|error| panic!("create {ROOT_ENV} {}: {error}", root.display()));
            root
        }
        None => default_root(),
    };
    root.canonicalize()
        .unwrap_or_else(|error| panic!("resolve test root {}: {error}", root.display()))
}

#[cfg(unix)]
fn default_root() -> PathBuf {
    PathBuf::from("/tmp")
}

#[cfg(not(unix))]
fn default_root() -> PathBuf {
    std::env::temp_dir()
}
