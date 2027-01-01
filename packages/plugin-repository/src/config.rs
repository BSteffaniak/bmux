//! What a host tells the library about itself.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use iroh_base::PublicKey;
use switchy_thread::sync::Arc;

use crate::location::RepositoryLocation;

/// The host's paths, build and policy.
#[derive(Debug, Clone)]
pub struct Config {
    /// The file holding the repository list and what was last seen of each.
    pub state_file: PathBuf,
    /// The folder holding each repository's last good index.
    pub cache_dir: PathBuf,
    /// The installed layout (see `bmux_plugin`'s installed layout reader).
    pub install_root: PathBuf,
    /// The target triple of the libraries the host loads.
    pub target: String,
    /// The compatibility strings the host accepts, most preferred first. A
    /// library built for any other is not installed.
    pub compatibility: Vec<String>,
    /// Repositories the host ships with, with the keys it trusts for them.
    pub builtin: Vec<BuiltinRepository>,
    /// The plugins the host ships with and their versions. They satisfy
    /// dependencies, and nothing installs over them.
    pub bundled: BTreeMap<String, String>,
    pub limits: Limits,
    /// Whether only signed repositories are accepted: neither plain files nor
    /// unsigned folders.
    pub signed_only: bool,
    /// Where GitHub answers which files a release has.
    pub github_api: String,
    /// The `User-Agent` of requests.
    pub user_agent: Option<String>,
    pub clock: Clock,
}

impl Config {
    /// A configuration with no built-in repositories or bundled plugins and the
    /// default limits.
    #[must_use]
    pub fn new(
        state_file: PathBuf,
        cache_dir: PathBuf,
        install_root: PathBuf,
        target: impl Into<String>,
        compatibility: Vec<String>,
    ) -> Self {
        Self {
            state_file,
            cache_dir,
            install_root,
            target: target.into(),
            compatibility,
            builtin: Vec::new(),
            bundled: BTreeMap::new(),
            limits: Limits::default(),
            signed_only: false,
            github_api: "https://api.github.com".to_owned(),
            user_agent: None,
            clock: Clock::default(),
        }
    }
}

/// A repository the host ships with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinRepository {
    pub location: RepositoryLocation,
    /// The key that signs it; only a local folder may have none.
    pub key: Option<PublicKey>,
}

/// The largest downloads accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub index_bytes: u64,
    pub library_bytes: u64,
    /// Of the archive of one release's resource files.
    pub resource_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            index_bytes: 8 * 1024 * 1024,
            library_bytes: 256 * 1024 * 1024,
            resource_bytes: crate::resources::MAX_ARCHIVE_BYTES,
        }
    }
}

/// The time an index's expiry is checked against, in Unix seconds.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> u64 + Send + Sync>);

impl Clock {
    /// A clock that asks `now` for Unix seconds.
    pub fn new(now: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self(Arc::new(now))
    }

    pub(crate) fn now(&self) -> u64 {
        (self.0)()
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::new(|| {
            switchy_time::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs())
        })
    }
}

impl fmt::Debug for Clock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Clock")
    }
}
