//! Snapshot-owned durable catalog. Entries belong to exact runtime targets;
//! retaining another entry never authorizes restoring it into this runtime.
use std::path::{Path, PathBuf};
use std::time::Duration;

use bmux_plugin::filesystem;
use bmux_snapshot_plugin_api::envelope::CombinedSnapshotEnvelope;
use bmux_snapshot_runtime::{
    SnapshotOrchestratorError as Error, SnapshotOrchestratorResult as Result,
};
use serde_json::{Value, json};
use switchy_fs::sync::{self, File, OpenOptions};
use switchy_time::Instant;

/// How often a save prepares the file again after another target's save got in
/// first, before it writes with the lock held.
const UNLOCKED_ATTEMPTS: usize = 5;

/// Where a section says which target it belongs to, if it does.
const OWNER: &str = "managed_target_identity";

pub(crate) struct ManagedCatalog {
    path: PathBuf,
    legacy: PathBuf,
    target: String,
    identity: Value,
    /// `identity` to the letter, as participants compare it.
    label: String,
}

impl ManagedCatalog {
    pub(crate) fn new(legacy: &Path, target: String, identity: &str) -> Result<Self> {
        validate_target(&target)?;
        let label = identity.to_owned();
        let identity: Value =
            serde_json::from_str(identity).map_err(|error| Error::Codec(error.to_string()))?;
        if !identity.is_object() {
            return Err(Error::Codec(
                "snapshot managed identity must be an object".into(),
            ));
        }
        Ok(Self {
            path: legacy.with_file_name("bmux-managed-snapshots-v1.json"),
            legacy: legacy.to_path_buf(),
            target,
            identity,
            label,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn target(&self) -> &str {
        &self.target
    }

    /// A catalog that holds `envelope` as this target's entry and no other.
    pub(crate) fn alone(&self, envelope: &CombinedSnapshotEnvelope) -> Result<Vec<u8>> {
        let entry = json!({"identity":self.identity,"envelope":envelope});
        let catalog = json!({"version":1,"targets":{self.target.as_str():entry}});
        serde_json::to_vec_pretty(&catalog).map_err(|error| Error::Codec(error.to_string()))
    }

    /// Take the writers' lock, shared by the servers of every target. Readers
    /// need none: the file is only ever replaced whole.
    fn lock(&self) -> Result<File> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| Error::Other("snapshot catalog has no parent".into()))?;
        sync::create_dir_all(parent).map_err(|error| io(&error))?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path.with_extension("lock"))
            .map_err(|error| io(&error))?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    switchy_thread::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    return Err(Error::Other(format!(
                        "snapshot catalog authority unavailable: {error}"
                    )));
                }
            }
        }
    }

    /// The file's contents, `None` when there is no file.
    fn read_bytes(&self) -> Result<Option<Vec<u8>>> {
        match sync::read(&self.path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io(&error)),
        }
    }

    fn read(&self) -> Result<Value> {
        Self::parse(self.read_bytes()?.as_deref())
    }

    fn parse(bytes: Option<&[u8]>) -> Result<Value> {
        let Some(bytes) = bytes else {
            return Ok(json!({"version":1,"targets":{}}));
        };
        let value: Value =
            serde_json::from_slice(bytes).map_err(|error| Error::Codec(error.to_string()))?;
        if value.as_object().is_none_or(|object| object.len() != 2)
            || value["version"].as_u64() != Some(1)
            || !value["targets"].is_object()
        {
            return Err(Error::Codec(
                "unsupported or corrupt managed snapshot catalog".into(),
            ));
        }
        for (target, entry) in value["targets"].as_object().expect("validated object") {
            validate_target(target)?;
            if entry.as_object().is_none_or(|object| object.len() != 2)
                || !entry["identity"].is_object()
            {
                return Err(Error::Codec(
                    "corrupt managed snapshot ownership entry".into(),
                ));
            }
            let envelope: CombinedSnapshotEnvelope =
                serde_json::from_value(entry["envelope"].clone())
                    .map_err(|error| Error::Codec(error.to_string()))?;
            envelope.validate()?;
        }
        Ok(value)
    }

    pub(crate) fn load(&self) -> Result<Option<CombinedSnapshotEnvelope>> {
        let catalog = self.read()?;
        let Some(entry) = catalog["targets"].get(&self.target) else {
            return Ok(None);
        };
        self.verify_entry(entry)?;
        serde_json::from_value(entry["envelope"].clone())
            .map(Some)
            .map_err(|error| Error::Codec(error.to_string()))
    }

    /// What the server of `source` saved, as if this one had: for somebody who chose to go on
    /// with it here. The entry itself is only read.
    pub(crate) fn adopt(&self, source: &str) -> Result<CombinedSnapshotEnvelope> {
        validate_target(source)?;
        if source == self.target {
            return Err(Error::Other(
                "that layout is this server's own; restore it instead".into(),
            ));
        }
        let mut catalog = self.read()?;
        let entry = catalog["targets"]
            .get_mut(source)
            .ok_or_else(|| Error::Other(format!("no layout is saved for target {source}")))?;
        let owner = entry["identity"].take();
        let mut envelope: CombinedSnapshotEnvelope =
            serde_json::from_value(entry["envelope"].take())
                .map_err(|error| Error::Codec(error.to_string()))?;
        for section in &mut envelope.sections {
            let Ok(mut payload) = serde_json::from_slice::<Value>(&section.bytes) else {
                continue;
            };
            let Some(Value::String(named)) = payload.get_mut(OWNER) else {
                continue;
            };
            // Any other owner is a mistake that restoring it finds.
            if serde_json::from_str::<Value>(named).is_ok_and(|named| named == owner) {
                named.clone_from(&self.label);
                section.bytes = serde_json::to_vec(&payload)
                    .map_err(|error| Error::Codec(error.to_string()))?;
            }
        }
        CombinedSnapshotEnvelope::build(envelope.sections)
    }

    fn verify_entry(&self, entry: &Value) -> Result<()> {
        if entry["identity"] != self.identity {
            return Err(Error::Other(
                "managed snapshot exact target identity mismatch; restore and replacement refused"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Merge this target's layout into the catalog.
    ///
    /// Writing and syncing took 20 to 40 ms each with four writers, and about
    /// 100 ms on a busier machine. Doing that under the lock made another
    /// target's save give up after its two seconds and lose its layout, so the
    /// file is prepared first and the lock held only to check that it is still
    /// current and to rename it.
    pub(crate) fn save(&self, envelope: &CombinedSnapshotEnvelope) -> Result<()> {
        envelope.validate()?;
        for _ in 0..UNLOCKED_ATTEMPTS {
            let seen = self.read_bytes()?;
            let staged = self.stage(seen.as_deref(), envelope)?;
            let transaction = self.lock()?;
            if self.read_bytes()? == seen {
                staged.replace().map_err(|error| io(&error))?;
                drop(transaction);
                return self.sync();
            }
        }
        // Others keep saving in between: take a turn that cannot be lost.
        let transaction = self.lock()?;
        let seen = self.read_bytes()?;
        self.stage(seen.as_deref(), envelope)?
            .replace()
            .map_err(|error| io(&error))?;
        drop(transaction);
        self.sync()
    }

    /// Write and sync the catalog `seen` with this target's entry replaced.
    fn stage(
        &self,
        seen: Option<&[u8]>,
        envelope: &CombinedSnapshotEnvelope,
    ) -> Result<filesystem::Staged> {
        let mut catalog = Self::parse(seen)?;
        if let Some(entry) = catalog["targets"].get(&self.target) {
            self.verify_entry(entry)?;
        }
        catalog["targets"][self.target.as_str()] =
            json!({"identity":self.identity,"envelope":envelope});
        let bytes =
            serde_json::to_vec(&catalog).map_err(|error| Error::Codec(error.to_string()))?;
        if let Some(parent) = self.path.parent() {
            sync::create_dir_all(parent).map_err(|error| io(&error))?;
        }
        filesystem::stage(&self.path, &bytes).map_err(|error| io(&error))
    }

    fn sync(&self) -> Result<()> {
        filesystem::sync_parent(&self.path).map_err(|error| io(&error))
    }

    /// Discovery is explicit even for a new target. Never choose a "latest"
    /// layout: another target's live processes and IDs are not ours to restore.
    pub(crate) fn discovery(&self) -> Result<String> {
        let catalog = self.read()?;
        let targets = catalog["targets"]
            .as_object()
            .expect("validated object")
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let legacy = match sync::symlink_metadata(&self.legacy) {
            Ok(_) => format!(
                "legacy snapshot retained at {} (explicit recovery only)",
                self.legacy.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                "no legacy snapshot".into()
            }
            Err(error) => return Err(io(&error)),
        };
        Ok(format!(
            "selected target {}; retained layout targets [{}] in {}; {legacy}; no cross-target restore",
            self.target,
            targets.join(", "),
            self.path.display()
        ))
    }
}

fn validate_target(target: &str) -> Result<()> {
    if target.len() != 64
        || !target
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(Error::Codec(
            "managed snapshot target must be a lowercase SHA-256 identity".into(),
        ));
    }
    Ok(())
}
fn io(error: &std::io::Error) -> Error {
    Error::Io(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn entries_merge_without_cross_target_restore_or_legacy_replacement() {
        let temp = switchy_fs::tempdir().unwrap();
        let legacy = temp.path().join("bmux-snapshot-v1.json");
        switchy_fs::sync::write(&legacy, b"retained legacy bytes").unwrap();
        let first = ManagedCatalog::new(&legacy, "a".repeat(64), r#"{"build":"one"}"#).unwrap();
        let second = ManagedCatalog::new(&legacy, "b".repeat(64), r#"{"build":"two"}"#).unwrap();
        let envelope = CombinedSnapshotEnvelope::build(Vec::new()).unwrap();
        first.save(&envelope).unwrap();
        assert!(second.load().unwrap().is_none());
        assert!(second.discovery().unwrap().contains(&"a".repeat(64)));
        second.save(&envelope).unwrap();
        assert!(first.load().unwrap().is_some());
        assert!(second.load().unwrap().is_some());
        assert_eq!(
            switchy_fs::sync::read(&legacy).unwrap(),
            b"retained legacy bytes"
        );
        let wrong = ManagedCatalog::new(&legacy, "a".repeat(64), r#"{"build":"other"}"#).unwrap();
        assert!(wrong.load().is_err());
        assert!(wrong.save(&envelope).is_err());
    }
    #[test]
    fn an_adopted_layout_is_this_targets_and_the_saved_one_stays() {
        use bmux_snapshot_plugin_api::envelope::SectionV1;
        let temp = switchy_fs::tempdir().unwrap();
        let legacy = temp.path().join("legacy.json");
        // As the environment has it: not how it would be written again.
        let (one, two) = (r#"{ "build": "one" }"#, r#"{ "build": "two" }"#);
        let old = ManagedCatalog::new(&legacy, "a".repeat(64), one).unwrap();
        let new = ManagedCatalog::new(&legacy, "b".repeat(64), two).unwrap();
        let section = |id: &str, payload: Value| SectionV1 {
            id: id.into(),
            version: 3,
            bytes: serde_json::to_vec(&payload).unwrap(),
        };
        let saved = CombinedSnapshotEnvelope::build(vec![
            section(
                "panes",
                json!({"managed_target_identity": one, "sessions": [1]}),
            ),
            section("others", json!({"managed_target_identity": "whose?"})),
            section("names", json!(["work"])),
        ])
        .unwrap();
        old.save(&saved).unwrap();
        let before = switchy_fs::sync::read(old.path()).unwrap();
        let adopted = new.adopt(&"a".repeat(64)).unwrap();
        adopted.validate().unwrap();
        let payload =
            |at: usize| -> Value { serde_json::from_slice(&adopted.sections[at].bytes).unwrap() };
        assert_eq!(
            payload(0),
            json!({"managed_target_identity": two, "sessions": [1]})
        );
        assert_eq!(payload(1), json!({"managed_target_identity": "whose?"}));
        assert_eq!(payload(2), json!(["work"]));
        assert_eq!(switchy_fs::sync::read(old.path()).unwrap(), before);
        assert!(new.adopt(&"b".repeat(64)).is_err(), "its own");
        assert!(new.adopt(&"c".repeat(64)).is_err(), "never saved");
        assert!(new.adopt("../a").is_err());
    }

    /// Startup and status read the catalog; another server's save, however
    /// slow, must not hold them up.
    #[test]
    fn reading_does_not_wait_for_a_writer() {
        let temp = switchy_fs::tempdir().unwrap();
        let legacy = temp.path().join("legacy.json");
        let catalog = ManagedCatalog::new(&legacy, "a".repeat(64), "{}").unwrap();
        let envelope = CombinedSnapshotEnvelope::build(Vec::new()).unwrap();
        catalog.save(&envelope).unwrap();
        let writer = catalog.lock().unwrap();
        assert!(catalog.load().unwrap().is_some());
        assert!(catalog.discovery().unwrap().contains(&"a".repeat(64)));
        // Writers still exclude each other, and give up rather than hang.
        assert!(catalog.save(&envelope).is_err());
        drop(writer);
        catalog.save(&envelope).unwrap();
    }

    #[test]
    fn independent_target_writers_merge_all_layouts() {
        let temp = switchy_fs::tempdir().unwrap();
        let legacy = temp.path().join("legacy.json");
        let workers: Vec<_> = (0..4)
            .map(|index| {
                let legacy = legacy.clone();
                switchy_thread::thread::spawn(move || {
                    let target = format!("{index:064x}");
                    let catalog = ManagedCatalog::new(&legacy, target, "{}").unwrap();
                    for _ in 0..10 {
                        catalog
                            .save(&CombinedSnapshotEnvelope::build(Vec::new()).unwrap())
                            .unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let catalog = ManagedCatalog::new(&legacy, "0".repeat(64), "{}").unwrap();
        assert_eq!(
            catalog.read().unwrap()["targets"]
                .as_object()
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn unknown_catalog_is_not_overwritten() {
        let temp = switchy_fs::tempdir().unwrap();
        let catalog =
            ManagedCatalog::new(&temp.path().join("legacy"), "a".repeat(64), "{}").unwrap();
        switchy_fs::sync::write(catalog.path(), br#"{"version":2,"targets":{}}"#).unwrap();
        let before = switchy_fs::sync::read(catalog.path()).unwrap();
        assert!(
            catalog
                .save(&CombinedSnapshotEnvelope::build(Vec::new()).unwrap())
                .is_err()
        );
        assert_eq!(switchy_fs::sync::read(catalog.path()).unwrap(), before);
    }
}
