//! Names given with `expose`, kept across server restarts.
//!
//! One JSON record, `<state_dir>/ports/exposed.json`, rewritten whole (to a
//! temporary file, then renamed over the old one) after every `expose` and
//! `unexpose`, and read once when the server's instance activates. An entry
//! that no longer reads as a name, address and sharing is skipped and
//! logged, so one bad entry costs only itself.
use bmux_ports_model::{Label, Sharing};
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
}

/// Where this runtime keeps its exposed names.
#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("ports").join("exposed.json"),
        }
    }

    /// The saved entries; none when nothing was saved or the record can't
    /// be read.
    pub fn load(&self) -> Vec<Entry> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                switchy_log::warn!(path = %self.path.display(), error = %error, "ports.store.unreadable");
                return Vec::new();
            }
        };
        let record: Record = match serde_json::from_str(&text) {
            Ok(record) if record_version_ok(&record) => record,
            Ok(_) | Err(_) => {
                switchy_log::warn!(path = %self.path.display(), "ports.store.invalid_record");
                return Vec::new();
            }
        };
        record
            .exposed
            .into_iter()
            .filter_map(|entry| {
                let parsed = Label::new(&entry.name).ok().zip(entry.address.parse().ok());
                if parsed.is_none() {
                    switchy_log::warn!(name = %entry.name, "ports.store.invalid_entry");
                }
                parsed.map(|(name, address)| Entry {
                    name,
                    address,
                    sharing: entry.sharing,
                })
            })
            .collect()
    }

    /// Replace the saved entries with `entries`.
    pub fn save(&self, entries: &[Entry]) -> std::io::Result<()> {
        let record = Record {
            version: VERSION,
            exposed: entries
                .iter()
                .map(|entry| RecordEntry {
                    name: entry.name.to_string(),
                    address: entry.address.to_string(),
                    sharing: entry.sharing,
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
            name: Label::new(name).unwrap(),
            address: SocketAddr::from(([127, 0, 0, 1], port)),
            sharing,
        }
    }

    #[test]
    fn entries_survive_a_save_and_load() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = Store::new(root.path());
        assert_eq!(store.load(), [] as [Entry; 0]);
        let entries = vec![
            entry("api", 3000, Sharing::FullDevices),
            entry("docs", 4000, Sharing::Local),
        ];
        store.save(&entries).unwrap();
        assert_eq!(store.load(), entries);
        store.save(&entries[1..]).unwrap();
        assert_eq!(store.load(), entries[1..]);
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
        assert_eq!(store.load(), [entry("ok", 3000, Sharing::Local)]);
        std::fs::write(root.path().join("ports").join("exposed.json"), "{}").unwrap();
        assert_eq!(store.load(), [] as [Entry; 0]);
    }
}
