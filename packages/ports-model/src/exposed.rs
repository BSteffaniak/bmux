//! Names given with `expose`, kept across server restarts.
//!
//! One JSON record, `<state_dir>/ports/exposed.json`, rewritten whole (to a
//! temporary file, then renamed over the old one) after every change, and
//! read when its owner starts (the bmux ports plugin, or `bmux-ports`). An
//! entry that no longer reads as a name, address and sharing is skipped and
//! reported, so one bad entry costs only itself.
use crate::{Label, Sharing, Transport};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;

/// A port named by hand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: Label,
    pub address: SocketAddr,
    pub sharing: Sharing,
    pub transport: Transport,
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u32,
    exposed: Vec<RecordEntry>,
}

#[derive(Serialize, Deserialize)]
struct RecordEntry {
    name: String,
    address: String,
    sharing: Sharing,
    /// Records from before UDP apps name TCP ports.
    #[serde(default)]
    transport: Transport,
}

/// Where this runtime keeps its exposed names.
#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    /// The record under `state_dir`.
    #[must_use]
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("ports").join("exposed.json"),
        }
    }

    /// The saved entries, and what was wrong with the record or any entry
    /// skipped. None when nothing was saved.
    #[must_use]
    pub fn load(&self) -> (Vec<Entry>, Vec<String>) {
        let path = self.path.display();
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (Vec::new(), Vec::new());
            }
            Err(error) => return (Vec::new(), vec![format!("{path}: {error}")]),
        };
        let record: Record = match serde_json::from_str(&text) {
            Ok(record) if record_version_ok(&record) => record,
            Ok(_) | Err(_) => {
                return (
                    Vec::new(),
                    vec![format!("{path}: not an exposed-names record")],
                );
            }
        };
        let mut problems = Vec::new();
        let entries = record
            .exposed
            .into_iter()
            .filter_map(|entry| {
                let parsed = Label::new(&entry.name).ok().zip(entry.address.parse().ok());
                if parsed.is_none() {
                    problems.push(format!(
                        "{path}: skipped {:?} at {:?}",
                        entry.name, entry.address
                    ));
                }
                parsed.map(|(name, address)| Entry {
                    name,
                    address,
                    sharing: entry.sharing,
                    transport: entry.transport,
                })
            })
            .collect();
        (entries, problems)
    }

    /// Replace the saved entries with `entries`.
    ///
    /// # Errors
    ///
    /// Fails when the directory or file can't be written.
    pub fn save(&self, entries: &[Entry]) -> std::io::Result<()> {
        let record = Record {
            version: VERSION,
            exposed: entries
                .iter()
                .map(|entry| RecordEntry {
                    name: entry.name.to_string(),
                    address: entry.address.to_string(),
                    sharing: entry.sharing,
                    transport: entry.transport,
                })
                .collect(),
        };
        let text = serde_json::to_string_pretty(&record).map_err(std::io::Error::other)?;
        let directory = self
            .path
            .parent()
            .ok_or_else(|| std::io::Error::other("the record has no directory"))?;
        std::fs::create_dir_all(directory)?;
        let temporary = self.path.with_extension("json.tmp");
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, &self.path)
    }
}

const fn record_version_ok(record: &Record) -> bool {
    record.version == VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, port: u16, sharing: Sharing) -> Entry {
        Entry {
            transport: Transport::Tcp,
            name: Label::new(name).unwrap(),
            address: SocketAddr::from(([127, 0, 0, 1], port)),
            sharing,
        }
    }

    #[test]
    fn entries_survive_a_save_and_load() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = Store::new(root.path());
        assert_eq!(store.load().0, [] as [Entry; 0]);
        let entries = vec![
            entry("api", 3000, Sharing::FullDevices),
            entry("docs", 4000, Sharing::Local),
        ];
        store.save(&entries).unwrap();
        assert_eq!(store.load().0, entries);
        store.save(&entries[1..]).unwrap();
        assert_eq!(store.load().0, entries[1..]);
    }

    #[test]
    fn a_bad_entry_costs_only_itself() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = Store::new(root.path());
        std::fs::create_dir_all(root.path().join("ports")).unwrap();
        std::fs::write(
            root.path().join("ports").join("exposed.json"),
            r#"{"version":1,"exposed":[
                {"name":"Not A Label","address":"127.0.0.1:1","sharing":"local"},
                {"name":"api","address":"nowhere","sharing":"local"},
                {"name":"ok","address":"127.0.0.1:3000","sharing":"local"}]}"#,
        )
        .unwrap();
        let (entries, problems) = store.load();
        assert_eq!(entries, [entry("ok", 3000, Sharing::Local)]);
        assert_eq!(problems.len(), 2, "{problems:?}");
        std::fs::write(root.path().join("ports").join("exposed.json"), "{}").unwrap();
        assert_eq!(store.load().0, [] as [Entry; 0]);
    }
}
