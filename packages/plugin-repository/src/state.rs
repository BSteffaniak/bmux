//! The repository list and what was last seen of each repository.

use std::path::{Path, PathBuf};

use bmux_plugin::filesystem;
use iroh_base::PublicKey;
use serde::{Deserialize, Serialize};

use crate::config::BuiltinRepository;
use crate::error::{Error, KeyChange, Result, io};
use crate::fs;
use crate::index::Expected;
use crate::key::fingerprint;
use crate::location::{PluginFiles, RepositoryLocation};
use crate::lock::FileLock;

const STATE_FORMAT: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub struct State {
    format: u32,
    repositories: Vec<Record>,
}

/// What is remembered of one repository.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub location: String,
    /// The approved key. For a built-in repository, only a key the user approved
    /// in place of the one the host ships.
    #[serde(default)]
    pub key: Option<PublicKey>,
    /// The built-in key that `key` replaces. When the host ships another one,
    /// that one counts again.
    #[serde(default)]
    pub replaces: Option<PublicKey>,
    /// Whether the user removed this built-in repository.
    #[serde(default)]
    pub hidden: bool,
    /// The highest revision accepted, and its payload's digest.
    #[serde(default)]
    pub revision: Option<u64>,
    #[serde(default)]
    pub payload_sha256: Option<String>,
    /// The next key, as the last accepted index announced it.
    #[serde(default)]
    pub successor: Option<PublicKey>,
    /// The unapproved key the repository was last signed by.
    #[serde(default)]
    pub offered_key: Option<PublicKey>,
    /// Set for plain files instead of a repository: what tells those its last
    /// index was made of from later ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<String>,
}

/// A configured repository: its record together with what the host ships.
#[derive(Debug, Clone)]
pub struct Repository {
    pub id: String,
    pub location: RepositoryLocation,
    pub builtin: bool,
    pub key: Option<PublicKey>,
    pub record: Record,
}

impl Repository {
    /// One that is not configured yet.
    pub fn new(location: RepositoryLocation, key: Option<PublicKey>) -> Self {
        let id = location.id();
        Self {
            record: Record {
                id: id.clone(),
                location: location.to_string(),
                key,
                ..Record::default()
            },
            id,
            location,
            builtin: false,
            key,
        }
    }

    /// The signature the repository's index must carry.
    pub const fn expected(&self) -> Result<Expected<'_>> {
        match &self.key {
            Some(key) => Ok(Expected::Key(key)),
            None if self.location.may_be_unsigned() => Ok(Expected::Unsigned),
            None => Err(Error::Unsigned),
        }
    }

    /// The change to approve when another key signed the repository.
    pub fn key_change(&self, new: PublicKey) -> KeyChange {
        KeyChange {
            repository: self.id.clone(),
            old: self.key,
            old_fingerprint: self.key.as_ref().map(fingerprint),
            new,
            new_fingerprint: fingerprint(&new),
            endorsed: self.record.successor == Some(new),
        }
    }

    pub fn pending_key_change(&self) -> Option<KeyChange> {
        self.record.offered_key.map(|new| self.key_change(new))
    }
}

impl State {
    /// The repositories in use: built-in ones, then added ones in order.
    pub fn repositories(&self, builtin: &[BuiltinRepository]) -> Vec<Repository> {
        let mut found: Vec<Repository> = Vec::new();
        for shipped in builtin {
            let repository = self.builtin(shipped);
            if !repository.record.hidden && found.iter().all(|other| other.id != repository.id) {
                found.push(repository);
            }
        }
        for record in &self.repositories {
            if builtin
                .iter()
                .any(|shipped| shipped.location.id() == record.id)
            {
                continue;
            }
            // A record of a repository the host no longer ships has no key of
            // its own; the user never approved one.
            let location = if record.files.is_some() {
                PluginFiles::parse(&record.location).map(RepositoryLocation::Files)
            } else {
                RepositoryLocation::parse(&record.location)
            };
            let Ok(location) = location else {
                continue;
            };
            if record.hidden || (record.key.is_none() && !location.may_be_unsigned()) {
                continue;
            }
            found.push(Repository {
                id: record.id.clone(),
                location,
                builtin: false,
                key: record.key,
                record: record.clone(),
            });
        }
        found
    }

    /// The built-in repository `shipped`, also when the user removed it.
    pub fn builtin(&self, shipped: &BuiltinRepository) -> Repository {
        let id = shipped.location.id();
        let record = self
            .repositories
            .iter()
            .find(|record| record.id == id)
            .cloned()
            .unwrap_or_else(|| Record {
                id: id.clone(),
                location: shipped.location.to_string(),
                ..Record::default()
            });
        let key = if record.key.is_some() && record.replaces == shipped.key {
            record.key
        } else {
            shipped.key
        };
        Repository {
            id,
            location: shipped.location.clone(),
            builtin: true,
            key,
            record,
        }
    }

    pub fn repository(&self, builtin: &[BuiltinRepository], id: &str) -> Result<Repository> {
        self.repositories(builtin)
            .into_iter()
            .find(|repository| repository.id == id)
            .ok_or_else(|| Error::UnknownRepository(id.to_owned()))
    }

    /// Store `record`, replacing the one with its id.
    pub fn put(&mut self, record: Record) {
        match self
            .repositories
            .iter_mut()
            .find(|existing| existing.id == record.id)
        {
            Some(existing) => *existing = record,
            None => self.repositories.push(record),
        }
    }

    pub fn remove(&mut self, id: &str) {
        self.repositories.retain(|record| record.id != id);
    }

    /// The ids of the places plain files came from.
    pub fn files(&self) -> Vec<String> {
        self.repositories
            .iter()
            .filter(|record| record.files.is_some())
            .map(|record| record.id.clone())
            .collect()
    }
}

/// The state file.
#[derive(Debug)]
pub struct StateFile(PathBuf);

impl StateFile {
    pub const fn new(path: PathBuf) -> Self {
        Self(path)
    }

    /// Hold this while reading, changing and saving the state.
    pub fn lock(&self) -> Result<FileLock> {
        if let Some(parent) = self.0.parent() {
            fs::create_dir_all(parent).map_err(io(parent))?;
        }
        let mut path = self.0.clone().into_os_string();
        path.push(".lock");
        let path = PathBuf::from(path);
        FileLock::acquire(&path).map_err(io(&path))
    }

    /// The saved state. A damaged file is an error, never an empty list: it
    /// holds the approved keys and the revisions already seen.
    pub fn load(&self) -> Result<State> {
        let bytes = match fs::read(&self.0) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(State {
                    format: STATE_FORMAT,
                    repositories: Vec::new(),
                });
            }
            Err(error) => return Err(io(&self.0)(error)),
        };
        let state: State =
            serde_json::from_slice(&bytes).map_err(|error| self.invalid(error.to_string()))?;
        if state.format != STATE_FORMAT {
            return Err(self.invalid(format!("unsupported format {}", state.format)));
        }
        Ok(state)
    }

    pub fn save(&self, state: &State) -> Result<()> {
        if let Some(parent) = self.0.parent() {
            filesystem::create_dir_all_durable(parent).map_err(io(parent))?;
        }
        write_json(&self.0, state)
    }

    fn invalid(&self, reason: String) -> Error {
        Error::State {
            path: self.0.clone(),
            reason,
        }
    }
}

/// Replace the file at `path` atomically.
pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|error| Error::State {
        path: path.to_path_buf(),
        reason: error.to_string(),
    })?;
    bytes.push(b'\n');
    filesystem::replace(path, &bytes).map_err(io(path))
}
