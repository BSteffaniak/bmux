//! Whose pairings a state directory uses: its own, or those of another one.
//!
//! A computer is paired with the user's machine, not with one of the servers
//! on it. A program that starts servers with state of their own (bterm) can
//! make these use the device key and the saved hosts of the user's usual one,
//! so that a device pairs once: `state_dir/connections/pairings.json` names it.
//! That is kept with the state rather than in the environment, because what a
//! pane starts (a test, a sandbox) inherits the pane's environment, and must
//! not get at the user's pairings by that.
//!
//! What a state directory is as a host (its host key and the devices it
//! trusts) always stays its own.
use crate::identity::DeviceKey;
use crate::known_hosts::KnownHosts;
use crate::storage::{self, PrivateDirectory, RecordStore};
use bmux_error::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const RECORD: &str = "pairings.json";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    /// The state directory with the pairings.
    state_dir: PathBuf,
}

/// What a server with state of its own does about the user's pairings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// Use the user's, unless this one has saved hosts of its own already.
    #[default]
    Auto,
    /// Use the user's. Those of its own are kept, but not used.
    Shared,
    /// Begin with a copy of the user's, which then goes its own way. To the
    /// hosts it stays the same device.
    Import,
    /// Have only its own.
    Separate,
}

/// The state directory with the device key and saved hosts that `state_dir`
/// uses: mostly itself. Asking creates nothing.
///
/// # Errors
///
/// Fails when the record that names another one can't be read. Its own are not
/// used instead: that would be another device, which no host knows.
pub fn directory(state_dir: &Path) -> Result<PathBuf> {
    let connections = state_dir.join("connections");
    if !storage::exists(&connections.join(RECORD)) {
        return Ok(state_dir.to_owned());
    }
    let store = RecordStore::new(PrivateDirectory::open(&connections)?, RECORD)?;
    let Some(bytes) = store.read()? else {
        return Ok(state_dir.to_owned());
    };
    let record: Record = serde_json::from_slice(&bytes)
        .ok()
        .context("the record of whose pairings to use is invalid")?;
    ensure!(
        record.version == 1 && switchy_fs::is_absolute(&record.state_dir),
        "the record of whose pairings to use is unsupported"
    );
    Ok(record.state_dir)
}

/// Make `state_dir` use the pairings of client `profile` as `choice` says,
/// where `usual` is the user's usual state directory.
///
/// # Errors
///
/// Fails when either can't be read, or what is chosen can't be written.
pub fn choose(state_dir: &Path, usual: &Path, profile: &str, choice: Choice) -> Result<()> {
    ensure!(
        storage::valid_component(profile),
        "invalid client profile name"
    );
    let same = |path: &Path| switchy_fs::sync::canonicalize(path).unwrap_or_else(|_| path.into());
    if same(state_dir) == same(usual) {
        return Ok(());
    }
    let shares = match choice {
        Choice::Shared => true,
        Choice::Auto => own_hosts_are_none(state_dir, profile)?,
        Choice::Import | Choice::Separate => false,
    };
    if !shares && !storage::exists(&state_dir.join("connections")) && choice != Choice::Import {
        return Ok(());
    }
    let root = storage::connections_dir(state_dir)?;
    let record = shares
        .then(|| {
            serde_json::to_vec(&Record {
                version: 1,
                state_dir: usual.to_owned(),
            })
        })
        .transpose()?;
    let store = RecordStore::new(PrivateDirectory::open(&root)?, RECORD)?;
    if store.read()? != record {
        store.transaction(|bytes| {
            *bytes = record;
            Ok(())
        })?;
    }
    if choice == Choice::Import {
        import(state_dir, usual, profile)?;
    }
    Ok(())
}

fn hosts_file(state_dir: &Path, profile: &str) -> PathBuf {
    let connections = state_dir.join("connections");
    connections
        .join("known-hosts")
        .join(format!("{profile}.json"))
}

fn own_hosts_are_none(state_dir: &Path, profile: &str) -> Result<bool> {
    if !storage::exists(&hosts_file(state_dir, profile)) {
        return Ok(true);
    }
    Ok(KnownHosts::open_own(state_dir, profile)?.list()?.is_empty())
}

/// Copy the device key and the hosts, once: hosts know a device by its key, so
/// one without the other is of no use.
fn import(state_dir: &Path, usual: &Path, profile: &str) -> Result<()> {
    if DeviceKey::exists(state_dir, profile)
        || !DeviceKey::exists(usual, profile)
        || !own_hosts_are_none(state_dir, profile)?
    {
        return Ok(());
    }
    let hosts = if storage::exists(&hosts_file(usual, profile)) {
        KnownHosts::open_own(usual, profile)?.list()?
    } else {
        return Ok(());
    };
    // The key last: it tells that all of this was done.
    let own = KnownHosts::open_own(state_dir, profile)?;
    for (alias, host) in hosts {
        own.insert(&alias, host)?;
    }
    DeviceKey::copy(usual, state_dir, profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::known_hosts::KnownHost;
    use switchy_fs::{TempDir, tempdir};

    const PROFILE: &str = "default";

    fn host(seed: u8) -> KnownHost {
        KnownHost {
            host_key: bmux_plugin_runtime::rt::quic::SecretKey::from_bytes(&[seed; 32])
                .public()
                .to_string(),
            addrs: Vec::new(),
            relay: None,
            principal: switchy_uuid::Uuid::nil(),
            role: None,
            last_path: None,
            last_runtime: None,
        }
    }

    /// The user's usual state, paired with `desk`, and another one.
    fn two() -> (TempDir, PathBuf, PathBuf) {
        let root = tempdir().unwrap();
        let (usual, other) = (root.path().join("usual"), root.path().join("other"));
        let hosts = KnownHosts::open(&usual, PROFILE).unwrap();
        hosts.insert("desk", host(1)).unwrap();
        DeviceKey::load_or_create(&usual, PROFILE).unwrap();
        (root, usual, other)
    }

    fn device(state_dir: &Path) -> String {
        let device = DeviceKey::load_or_create(state_dir, PROFILE).unwrap();
        device.public().to_string()
    }

    fn hosts(state_dir: &Path) -> Vec<String> {
        let hosts = KnownHosts::open(state_dir, PROFILE).unwrap();
        hosts.list().unwrap().into_keys().collect()
    }

    #[test]
    fn a_device_pairs_once_for_both() {
        let (_root, usual, other) = two();
        choose(&other, &usual, PROFILE, Choice::Auto).unwrap();
        assert_eq!(device(&other), device(&usual));
        assert_eq!(hosts(&other), ["desk"]);
        // Whichever pairs, both know it.
        let paired = KnownHosts::open(&other, PROFILE).unwrap();
        paired.insert("lap", host(2)).unwrap();
        assert_eq!(hosts(&usual), ["desk", "lap"]);
        // As a host, each is itself.
        let key = |of: &Path| crate::identity::HostKey::load_or_create(of).unwrap();
        assert_ne!(key(&other).public(), key(&usual).public());
        // And again, it stays so.
        choose(&other, &usual, PROFILE, Choice::Auto).unwrap();
        assert_eq!(hosts(&other), ["desk", "lap"]);
    }

    #[test]
    fn hosts_of_its_own_are_not_hidden_unasked() {
        let (_root, usual, other) = two();
        let own = KnownHosts::open(&other, PROFILE).unwrap();
        own.insert("shed", host(3)).unwrap();
        let before = device(&other);
        choose(&other, &usual, PROFILE, Choice::Auto).unwrap();
        assert_eq!(
            (hosts(&other), device(&other)),
            (vec!["shed".into()], before.clone())
        );
        choose(&other, &usual, PROFILE, Choice::Shared).unwrap();
        assert_eq!(hosts(&other), ["desk"]);
        choose(&other, &usual, PROFILE, Choice::Separate).unwrap();
        assert_eq!(
            (hosts(&other), device(&other)),
            (vec!["shed".into()], before)
        );
    }

    #[test]
    fn a_copy_goes_its_own_way() {
        let (_root, usual, other) = two();
        choose(&other, &usual, PROFILE, Choice::Import).unwrap();
        assert_eq!(device(&other), device(&usual));
        let copy = KnownHosts::open(&other, PROFILE).unwrap();
        assert!(copy.forget("desk").is_ok());
        choose(&other, &usual, PROFILE, Choice::Import).unwrap();
        assert!(hosts(&other).is_empty(), "it was imported once more");
        assert_eq!(hosts(&usual), ["desk"]);
    }

    #[test]
    fn those_that_are_separate_or_the_same_need_no_record() {
        let (_root, usual, other) = two();
        choose(&other, &usual, PROFILE, Choice::Separate).unwrap();
        assert!(!switchy_fs::exists(&other));
        choose(&usual, &usual, PROFILE, Choice::Shared).unwrap();
        assert_eq!(directory(&usual).unwrap(), usual);
        assert_eq!(directory(&other).unwrap(), other);
    }

    #[test]
    fn a_broken_record_makes_no_new_device() {
        let (_root, usual, other) = two();
        choose(&other, &usual, PROFILE, Choice::Shared).unwrap();
        switchy_fs::sync::write(other.join("connections").join(RECORD), "{").unwrap();
        assert!(DeviceKey::load_or_create(&other, PROFILE).is_err());
        assert!(KnownHosts::open(&other, PROFILE).is_err());
        assert!(!DeviceKey::exists(&other, PROFILE));
    }
}
