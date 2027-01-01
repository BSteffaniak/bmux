//! The configured repositories: approving, listing and refreshing them.

use std::collections::BTreeSet;
use std::path::PathBuf;

use bmux_plugin::{discover_installed_plugins, filesystem};
use bmux_plugin_runtime::rt;
use iroh_base::PublicKey;
use switchy_thread::sync::Arc;

use crate::config::Config;
use crate::error::{Error, KeyChange, Result, io};
use crate::fetch::Fetcher;
use crate::files::FilesIndex;
use crate::fs;
use crate::index::{self, Expected, Index, Refusal, Verified};
use crate::key::fingerprint;
use crate::location::{PluginFiles, RepositoryLocation};
use crate::state::{Repository, StateFile};

/// The repositories, installed plugins and installs of one host.
///
/// Clones share it. Any number of processes may use the same paths at once.
#[derive(Debug, Clone)]
pub struct PluginRepositories {
    inner: Arc<Inner>,
}

#[derive(Debug)]
pub struct Inner {
    pub config: Config,
    pub fetcher: Fetcher,
    pub state: StateFile,
}

/// What a repository says before it is trusted. Show it, with
/// `fingerprint` and a warning when it is `third_party`, and pass `key` to
/// [`PluginRepositories::add`] once the user approves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub id: String,
    pub location: RepositoryLocation,
    /// The name and description the repository gives itself.
    pub name: String,
    pub description: String,
    /// The key that signed the index; `None` for an unsigned local folder.
    pub key: Option<PublicKey>,
    pub fingerprint: Option<String>,
    /// Whether the host does not ship this repository with this key.
    pub third_party: bool,
    pub revision: u64,
    pub plugins: usize,
}

/// A configured repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryInfo {
    pub id: String,
    pub location: RepositoryLocation,
    /// From the last good index, when there is one.
    pub name: Option<String>,
    pub description: Option<String>,
    pub revision: Option<u64>,
    /// Unix seconds.
    pub issued_at: Option<u64>,
    /// Unix seconds.
    pub expires_at: Option<u64>,
    /// The approved key.
    pub key: Option<PublicKey>,
    pub fingerprint: Option<String>,
    /// Whether the host does not ship this repository.
    pub third_party: bool,
    /// The unapproved key that now signs the repository. Until it is approved
    /// nothing is updated from here.
    pub key_change: Option<KeyChange>,
    /// Why the repository's plugins cannot be listed now, if they cannot.
    pub problem: Option<String>,
}

impl PluginRepositories {
    #[must_use]
    pub fn new(mut config: Config) -> Self {
        for shipped in &mut config.builtin {
            // One that does not exist yet reports that when it is refreshed.
            if let Ok(location) = shipped.location.clone().resolved() {
                shipped.location = location;
            }
        }
        Self {
            inner: Arc::new(Inner {
                fetcher: Fetcher::new(config.user_agent.clone()),
                state: StateFile::new(config.state_file.clone()),
                config,
            }),
        }
    }

    #[must_use]
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Inner) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let inner = Arc::clone(&self.inner);
        rt::spawn_blocking(move || work(&inner))
            .await
            .map_err(|error| Error::Interrupted(error.to_string()))?
    }

    /// Read a repository without trusting it, to ask the user about its key.
    /// Nothing is stored.
    ///
    /// # Errors
    ///
    /// Fails when the index cannot be read, is invalid or expired, or is
    /// unsigned and not in a local folder.
    pub async fn probe(&self, location: RepositoryLocation) -> Result<Probe> {
        self.run(|inner| inner.probe(location)).await
    }

    /// Add a repository the user approved with exactly `key` (`None` only for an
    /// unsigned local folder). Adding a built-in repository brings it back after
    /// [`Self::remove`].
    ///
    /// # Errors
    ///
    /// Fails with [`Error::KeyMismatch`] when the repository is not signed by
    /// `key`, and for a repository that is already configured or whose index
    /// is refused.
    pub async fn add(
        &self,
        location: RepositoryLocation,
        key: Option<PublicKey>,
    ) -> Result<RepositoryInfo> {
        self.run(move |inner| inner.add(location, key)).await
    }

    /// Remove a repository. Plugins installed from it stay, pinned to it. A
    /// built-in repository is hidden until it is added again.
    ///
    /// # Errors
    ///
    /// Fails when it is not configured or the state cannot be written.
    pub async fn remove_repository(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.run(move |inner| inner.remove_repository(&id)).await
    }

    /// The configured repositories, built-in ones first, from local files only.
    ///
    /// # Errors
    ///
    /// Fails when the state file cannot be read. A repository's own problem is in
    /// its [`RepositoryInfo::problem`].
    pub async fn repositories(&self) -> Result<Vec<RepositoryInfo>> {
        self.run(|inner| {
            let state = inner.state.load()?;
            Ok(state
                .repositories(&inner.config.builtin)
                .iter()
                .map(|repository| inner.info(repository))
                .collect())
        })
        .await
    }

    /// Download the repository's index and keep it if it is good. Whatever is
    /// refused, the last good index stays.
    ///
    /// # Errors
    ///
    /// [`Error::KeyChanged`] when another key signed it, which also stops
    /// installs from the repository until [`Self::approve_key`] or until its
    /// approved key signs it again; other errors for an index that cannot be
    /// read, does not match its signature, is invalid or expired, has a lower
    /// revision than one seen before, or changes a revision's content.
    pub async fn refresh(&self, id: &str) -> Result<RepositoryInfo> {
        let id = id.to_owned();
        self.run(move |inner| inner.refresh(&id)).await
    }

    /// Accept `key`, the one [`Error::KeyChanged`] or
    /// [`RepositoryInfo::key_change`] reported, in place of the approved key.
    /// Refresh the repository afterwards.
    ///
    /// # Errors
    ///
    /// Fails when `key` is not the key the repository was last signed by.
    pub async fn approve_key(&self, id: &str, key: PublicKey) -> Result<()> {
        let id = id.to_owned();
        self.run(move |inner| inner.approve_key(&id, key)).await
    }
}

impl Inner {
    fn probe(&self, location: RepositoryLocation) -> Result<Probe> {
        let location = location.resolved()?;
        let bytes = self.download_index(&location)?;
        let expected = Expected::Any {
            unsigned_ok: location.may_be_unsigned() && !self.config.signed_only,
        };
        let verified = index::verify(&bytes, &expected).map_err(|refusal| match refusal {
            Refusal::Error(error) => error,
            Refusal::OtherKey(_) => Error::Signature,
        })?;
        let index = verified.index()?;
        self.check_expiry(&index)?;
        let id = location.id();
        let builtin = self
            .config
            .builtin
            .iter()
            .any(|shipped| shipped.location.id() == id && shipped.key == verified.key);
        Ok(Probe {
            id,
            location,
            name: index.name,
            description: index.description,
            key: verified.key,
            fingerprint: verified.key.as_ref().map(fingerprint),
            third_party: !builtin,
            revision: index.revision,
            plugins: index.plugins.len(),
        })
    }

    fn add(&self, location: RepositoryLocation, key: Option<PublicKey>) -> Result<RepositoryInfo> {
        let location = location.resolved()?;
        let id = location.id();
        let bytes = self.download_index(&location)?;
        let _lock = self.state.lock()?;
        let mut state = self.state.load()?;
        if state.repository(&self.config.builtin, &id).is_ok() {
            return Err(Error::RepositoryExists(id));
        }
        let shipped = self
            .config
            .builtin
            .iter()
            .find(|shipped| shipped.location.id() == id);
        let mut repository = shipped.map_or_else(
            || Repository::new(location.clone(), key),
            |shipped| state.builtin(shipped),
        );
        if repository.key != key {
            return Err(Error::KeyMismatch {
                approved: key_name(key.as_ref()),
                offered: key_name(repository.key.as_ref()),
            });
        }
        repository.record.hidden = false;
        match self.accept(&mut repository, &bytes) {
            Err(Error::KeyChanged(change)) => Err(Error::KeyMismatch {
                approved: key_name(key.as_ref()),
                offered: change.new_fingerprint,
            }),
            Err(error) => Err(error),
            Ok(()) => {
                state.put(repository.record.clone());
                self.state.save(&state)?;
                Ok(self.info(&repository))
            }
        }
    }

    fn remove_repository(&self, id: &str) -> Result<()> {
        let _lock = self.state.lock()?;
        let mut state = self.state.load()?;
        let mut repository = state.repository(&self.config.builtin, id)?;
        if repository.builtin {
            // The revision seen stays, so an older index is still refused later.
            repository.record.hidden = true;
            state.put(repository.record);
        } else {
            state.remove(id);
        }
        self.state.save(&state)?;
        match fs::remove_file(self.cache_file(id)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(io(&self.cache_file(id))(error))
            }
            _ => Ok(()),
        }
    }

    fn refresh(&self, id: &str) -> Result<RepositoryInfo> {
        let location = self
            .state
            .load()?
            .repository(&self.config.builtin, id)?
            .location;
        // Not under the lock: a slow server must not stop other processes.
        let bytes = match &location {
            RepositoryLocation::Files(files) => {
                return self.refresh_files(id, files);
            }
            _ => self.download_index(&location)?,
        };
        let _lock = self.state.lock()?;
        let mut state = self.state.load()?;
        let mut repository = state.repository(&self.config.builtin, id)?;
        let outcome = self.accept(&mut repository, &bytes);
        if matches!(outcome, Ok(()) | Err(Error::KeyChanged(_))) {
            state.put(repository.record.clone());
            self.state.save(&state)?;
        }
        outcome?;
        Ok(self.info(&repository))
    }

    /// Look for newer files at a place plugins were installed from. Only a
    /// GitHub repository gets any: an address or a path is of one version, and
    /// whoever has another names it.
    fn refresh_files(&self, id: &str, files: &PluginFiles) -> Result<RepositoryInfo> {
        let repository = self.state.load()?.repository(&self.config.builtin, id)?;
        if matches!(files, PluginFiles::GitHub { .. })
            && let Some(index) = self.read_files(&repository, files)?
        {
            self.record_files(&index)?;
        }
        let repository = self.state.load()?.repository(&self.config.builtin, id)?;
        Ok(self.info(&repository))
    }

    /// Keep the index made of plain files, and the place they are at.
    pub fn record_files(&self, index: &FilesIndex) -> Result<()> {
        let _lock = self.state.lock()?;
        let mut state = self.state.load()?;
        let mut repository = state
            .repository(&self.config.builtin, &index.location.id())
            .unwrap_or_else(|_| Repository::new(index.location.clone(), None));
        self.accept(&mut repository, &index.bytes)
            .map_err(|error| match error {
                // Someone else read the files again in the meantime.
                Error::RevisionRollback { .. } | Error::RevisionReused { .. } => {
                    Error::Stale(format!("the files of {} have changed", index.location))
                }
                error => error,
            })?;
        repository.record.files = Some(index.seen.clone());
        state.put(repository.record);
        self.state.save(&state)
    }

    /// Forget the places of plain files that no installed plugin came from.
    pub fn forget_unused_files(&self) -> Result<()> {
        let _lock = self.state.lock()?;
        let mut state = self.state.load()?;
        let places = state.files();
        if places.is_empty() {
            return Ok(());
        }
        let mut used = BTreeSet::new();
        for plugin in discover_installed_plugins(&self.config.install_root)?.into_values() {
            let Ok(plugin) = plugin else {
                // Where a damaged one came from is unknown.
                return Ok(());
            };
            let selection = plugin.selection.into_iter();
            used.extend(
                selection
                    .flat_map(|selection| [selection.current, selection.previous, selection.staged])
                    .flatten()
                    .filter_map(|version| Some(version.origin?.repository)),
            );
        }
        let unused: Vec<_> = places.into_iter().filter(|id| !used.contains(id)).collect();
        if unused.is_empty() {
            return Ok(());
        }
        for id in &unused {
            state.remove(id);
        }
        self.state.save(&state)?;
        for id in &unused {
            // Without its record a cached index means nothing.
            let _ = fs::remove_file(self.cache_file(id));
        }
        Ok(())
    }

    /// Check a downloaded index against `repository`. A good one is cached and
    /// recorded; one signed by another key is recorded as that. The caller holds
    /// the state lock and saves the record.
    fn accept(&self, repository: &mut Repository, bytes: &[u8]) -> Result<()> {
        self.check_policy(repository)?;
        let verified = match index::verify(bytes, &repository.expected()?) {
            Ok(verified) => verified,
            Err(Refusal::Error(error)) => return Err(error),
            Err(Refusal::OtherKey(new)) => {
                repository.record.offered_key = Some(new);
                return Err(Error::KeyChanged(Box::new(repository.key_change(new))));
            }
        };
        let index = verified.index()?;
        self.check_expiry(&index)?;
        check_revision(repository, &index, &verified)?;
        // The cache first: a cached index newer than the record is still good, an
        // older one is not.
        let directory = &self.config.cache_dir;
        filesystem::create_dir_all_durable(directory).map_err(io(directory))?;
        let path = self.cache_file(&repository.id);
        filesystem::replace(&path, bytes).map_err(io(&path))?;
        let record = &mut repository.record;
        record.revision = Some(index.revision);
        record.payload_sha256 = Some(verified.payload_sha256);
        record.successor = index.successor;
        record.offered_key = None;
        Ok(())
    }

    fn approve_key(&self, id: &str, key: PublicKey) -> Result<()> {
        let _lock = self.state.lock()?;
        let mut state = self.state.load()?;
        let Repository {
            builtin,
            location,
            mut record,
            ..
        } = state.repository(&self.config.builtin, id)?;
        if record.offered_key != Some(key) {
            return Err(Error::KeyMismatch {
                approved: fingerprint(&key),
                offered: key_name(record.offered_key.as_ref()),
            });
        }
        record.replaces = if builtin {
            self.config
                .builtin
                .iter()
                .find(|shipped| shipped.location == location)
                .and_then(|shipped| shipped.key)
        } else {
            None
        };
        record.key = Some(key);
        record.offered_key = None;
        record.successor = None;
        state.put(record);
        self.state.save(&state)
    }

    fn info(&self, repository: &Repository) -> RepositoryInfo {
        self.load(repository).0
    }

    /// What is known of `repository`, and its last good index if it still is.
    pub fn load(&self, repository: &Repository) -> (RepositoryInfo, Option<Index>) {
        Self::describe(repository, self.cached_index(repository))
    }

    /// What is known of `repository` when `index` is what it offers.
    pub fn describe(
        repository: &Repository,
        index: Result<Index>,
    ) -> (RepositoryInfo, Option<Index>) {
        let (loaded, problem) = match index {
            Ok(index) => (Some(index), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let index = loaded.as_ref();
        let info = RepositoryInfo {
            id: repository.id.clone(),
            location: repository.location.clone(),
            name: index.map(|index| index.name.clone()),
            description: index.map(|index| index.description.clone()),
            revision: index.map(|index| index.revision),
            issued_at: index.map(|index| index.issued_at),
            expires_at: index.map(|index| index.expires_at),
            key: repository.key,
            fingerprint: repository.key.as_ref().map(fingerprint),
            third_party: !repository.builtin,
            key_change: repository.pending_key_change(),
            problem,
        };
        (info, loaded)
    }

    /// The last good index, checked as if it had just been downloaded.
    pub fn cached_index(&self, repository: &Repository) -> Result<Index> {
        self.check_policy(repository)?;
        let path = self.cache_file(&repository.id);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::NotRefreshed(repository.id.clone()));
            }
            Err(error) => return Err(io(&path)(error)),
        };
        let verified = match index::verify(&bytes, &repository.expected()?) {
            Ok(verified) => verified,
            Err(Refusal::Error(error)) => return Err(error),
            // Kept from before a new key was approved.
            Err(Refusal::OtherKey(_)) => {
                return Err(Error::NotRefreshed(repository.id.clone()));
            }
        };
        let index = verified.index()?;
        self.check_expiry(&index)?;
        check_revision(repository, &index, &verified)?;
        Ok(index)
    }

    fn download_index(&self, location: &RepositoryLocation) -> Result<Vec<u8>> {
        self.fetcher.index(location, self.config.limits.index_bytes)
    }

    const fn check_policy(&self, repository: &Repository) -> Result<()> {
        if self.config.signed_only && repository.key.is_none() {
            return Err(Error::SignedOnly);
        }
        Ok(())
    }

    fn check_expiry(&self, index: &Index) -> Result<()> {
        let now = self.config.clock.now();
        if now >= index.expires_at {
            let seconds = now - index.expires_at;
            return Err(Error::Expired { seconds });
        }
        Ok(())
    }

    fn cache_file(&self, id: &str) -> PathBuf {
        self.config.cache_dir.join(format!("{id}.json"))
    }
}

fn check_revision(repository: &Repository, index: &Index, verified: &Verified) -> Result<()> {
    let offered = index.revision;
    match repository.record.revision {
        Some(seen) if offered < seen => Err(Error::RevisionRollback { seen, offered }),
        Some(seen)
            if offered == seen
                && repository.record.payload_sha256.as_ref() != Some(&verified.payload_sha256) =>
        {
            Err(Error::RevisionReused { revision: seen })
        }
        _ => Ok(()),
    }
}

fn key_name(key: Option<&PublicKey>) -> String {
    key.map_or_else(|| "no key".to_owned(), fingerprint)
}
