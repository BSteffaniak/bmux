//! What can go wrong, in terms a host can show.

use std::path::{Path, PathBuf};

use bmux_plugin::InstalledArtifactError;
use iroh_base::PublicKey;

use crate::plan::Conflict;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, switchy_error_derive::Error)]
pub enum Error {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not download {url}: {reason}")]
    Http { url: String, reason: String },
    #[error("{0}")]
    Location(String),
    #[error("{what} is larger than the {limit} bytes accepted")]
    TooLarge { what: String, limit: u64 },
    #[error("the repository index is not valid: {0}")]
    Index(String),
    #[error("the repository is not signed; only a local folder may be unsigned")]
    Unsigned,
    #[error("this host is set to accept only signed repositories, which this is not")]
    SignedOnly,
    #[error("{0}")]
    Files(String),
    #[error("the repository index does not match its signature")]
    Signature,
    #[error("{0}")]
    KeyChanged(Box<KeyChange>),
    #[error("the repository is signed by {offered}, not by the approved key {approved}")]
    KeyMismatch { approved: String, offered: String },
    #[error("the repository index expired {seconds} seconds ago; its owner must publish a new one")]
    Expired { seconds: u64 },
    #[error("the repository offered revision {offered}, older than revision {seen} seen before")]
    RevisionRollback { seen: u64, offered: u64 },
    #[error("the repository changed the content of revision {revision} without a new revision")]
    RevisionReused { revision: u64 },
    #[error("no repository '{0}' is configured")]
    UnknownRepository(String),
    #[error("the repository '{0}' is already configured")]
    RepositoryExists(String),
    #[error("the repository '{0}' has no index yet; refresh it")]
    NotRefreshed(String),
    #[error("{}: {reason}", path.display())]
    State { path: PathBuf, reason: String },
    #[error("the plan cannot be installed: {}", list(.0))]
    Conflicts(Vec<Conflict>),
    #[error("{0}; make a new plan")]
    Stale(String),
    #[error("{file} has {actual} bytes, not the {expected} the index states")]
    Size {
        file: String,
        expected: u64,
        actual: u64,
    },
    #[error("{file} does not match the digest the index states")]
    Digest { file: String },
    #[error("the library of '{plugin_id}' disagrees with the repository index about its {field}")]
    Record {
        plugin_id: String,
        field: &'static str,
    },
    #[error(
        "the resource files of '{plugin_id}' disagree with the repository index about its {field}"
    )]
    ResourceRecord {
        plugin_id: String,
        field: &'static str,
    },
    #[error("the resource files are not acceptable: {0}")]
    Resources(String),
    #[error("the installed resource files of '{0}' are damaged")]
    DamagedResources(String),
    #[error("the library is not a packaged plugin: {0}")]
    Library(String),
    #[error("the plugin '{0}' is not installed")]
    NotInstalled(String),
    #[error("the plugin '{0}' has no previous version to go back to")]
    NoPreviousVersion(String),
    #[error(transparent)]
    Installed(#[from] InstalledArtifactError),
    #[error("cannot publish: {0}")]
    Publish(String),
    #[error("{0}")]
    SigningKey(&'static str),
    #[error("the operation did not finish: {0}")]
    Interrupted(String),
}

/// A repository is now signed by a key the user has not approved.
#[derive(Debug, Clone, PartialEq, Eq, switchy_error_derive::Error)]
#[error(
    "the repository '{repository}' is now signed by {new_fingerprint} instead of {} ({}); \
     its updates stop until the new key is approved",
    old_fingerprint.as_deref().unwrap_or("no key"),
    if *endorsed { "the old key announced the new one" } else { "the old key did not announce it" }
)]
pub struct KeyChange {
    /// The repository's id.
    pub repository: String,
    /// The approved key; `None` for a folder approved while it was unsigned.
    pub old: Option<PublicKey>,
    pub old_fingerprint: Option<String>,
    pub new: PublicKey,
    pub new_fingerprint: String,
    /// Whether the last index the old key signed named the new key as its
    /// successor.
    pub endorsed: bool,
}

fn list(conflicts: &[Conflict]) -> String {
    let texts: Vec<_> = conflicts.iter().map(ToString::to_string).collect();
    texts.join("; ")
}

pub fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_path_buf(),
        source,
    }
}
