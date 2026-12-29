//! Commands on hosts ([`bmux_remote_transport::command`]): the runner on this
//! machine, and what this machine learned of the hosts it ran some on.
use crate::storage::{self, PrivateDirectory, RecordStore};
use bmux_error::{Context as _, Result};
use bmux_remote_transport::command::host::{Host, no_record};
use bmux_remote_transport::command::{About, Refused, records::Records};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Runs commands on this machine, in the user's home directory.
///
/// # Errors
///
/// The record of commands can't be kept under `state_dir`: what devices are
/// told then.
pub fn host(state_dir: &Path) -> std::result::Result<Host, Refused> {
    let records = Records::open(state_dir).map_err(|error| {
        switchy_log::warn!(error = %error, "connections.commands.unavailable");
        no_record(&error)
    })?;
    Ok(Host::new(records, switchy_fs::directories::home_dir()))
}

/// What a host said of itself, last time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    #[serde(flatten)]
    pub about: About,
    /// Unix seconds.
    pub at: u64,
}

/// What hosts said of themselves, by [`key`]. A host that says something else
/// later is believed then; nothing is decided by this but what is shown.
pub struct Facts(RecordStore);

const RECORD: &str = "host-facts.json";
/// Hosts come and go; these are kept.
const CAPACITY: usize = 500;

/// How a host is known here: a paired one by its pinned key, so that a renamed
/// one stays itself.
pub fn key(host_key: Option<&str>, source: &str, name: &str) -> String {
    host_key.map_or_else(|| format!("{source}:{name}"), ToOwned::to_owned)
}

impl Facts {
    pub fn open(state_dir: &Path) -> Result<Self> {
        let root = storage::connections_dir(state_dir)?;
        RecordStore::new(PrivateDirectory::open(&root)?, RECORD).map(Self)
    }

    /// Whether any were ever kept: looking creates nothing.
    pub fn exist(state_dir: &Path) -> bool {
        storage::exists(&state_dir.join("connections").join(RECORD))
    }

    pub fn all(&self) -> Result<BTreeMap<String, Fact>> {
        parse(self.0.read()?.as_deref())
    }

    /// Remember what the host known as `key` said, if it is news.
    pub fn learn(&self, key: &str, about: &About) -> Result<()> {
        if self
            .all()?
            .get(key)
            .is_some_and(|fact| fact.about == *about)
        {
            return Ok(());
        }
        self.0.transaction(|bytes| {
            let mut facts = parse(bytes.as_deref())?;
            facts.insert(
                key.to_owned(),
                Fact {
                    about: about.clone(),
                    at: crate::trust::now_secs(),
                },
            );
            while facts.len() > CAPACITY {
                let oldest = facts.iter().min_by_key(|(_, fact)| fact.at);
                let Some(oldest) = oldest.map(|(key, _)| key.clone()) else {
                    break;
                };
                facts.remove(&oldest);
            }
            *bytes = Some(serde_json::to_vec(&facts)?);
            Ok(())
        })
    }
}

/// Forget what the host known as `key` said: it is another to this device now.
pub fn forget(state_dir: &Path, key: &str) {
    let forgotten = || {
        if !Facts::exist(state_dir) {
            return Ok(());
        }
        Facts::open(state_dir)?.0.transaction(|bytes| {
            let mut facts = parse(bytes.as_deref())?;
            facts.remove(key);
            *bytes = Some(serde_json::to_vec(&facts)?);
            Ok(())
        })
    };
    if let Err(error) = forgotten() {
        switchy_log::warn!(error = %error, "connections.host_facts.not_forgotten");
    }
}

fn parse(bytes: Option<&[u8]>) -> Result<BTreeMap<String, Fact>> {
    bytes.map_or_else(
        || Ok(BTreeMap::new()),
        |bytes| serde_json::from_slice(bytes).context("what is known of hosts is unreadable"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_are_kept_until_the_host_says_something_else() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let facts = Facts::open(root.path()).unwrap();
        assert!(facts.all().unwrap().is_empty());
        let mut about = bmux_remote_transport::command::host::about(true, None);
        facts.learn("key", &about).unwrap();
        about.may_run = false;
        facts.learn("key", &about).unwrap();
        facts.learn("ssh:big", &about).unwrap();
        let known = Facts::open(root.path()).unwrap().all().unwrap();
        assert_eq!(known.keys().collect::<Vec<_>>(), ["key", "ssh:big"]);
        assert_eq!(known["key"].about, about);

        // It paired again: what it said before may be wrong now.
        forget(root.path(), "key");
        let known = facts.all().unwrap();
        assert_eq!(known.keys().collect::<Vec<_>>(), ["ssh:big"]);
    }
}
