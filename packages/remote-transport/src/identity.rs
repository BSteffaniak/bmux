//! Machine host key and per-profile device keys, both used directly as Iroh
//! endpoint keys. Key purposes stay separate: a host key is never a device key.
//!
//! - host key: `state_dir/connections/host.key`
//! - device key: `state_dir/connections/devices/<profile>.key`
use crate::storage::{self, HeldLock, PrivateDirectory};
use bmux_error::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::path::Path;

const HOST_PURPOSE: &str = "bmux.connections.host.v1";
const DEVICE_PURPOSE: &str = "bmux.connections.device.v1";
const KEY_LIMIT: u64 = 4_096;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct KeyRecord {
    version: u32,
    purpose: String,
    secret: [u8; 32],
    public: String,
}

/// The record of a newly generated key.
fn generate(purpose: &str) -> Result<Vec<u8>> {
    let secret = crate::randomness::secret_key();
    Ok(serde_json::to_vec(&KeyRecord {
        version: 1,
        purpose: purpose.to_owned(),
        secret: secret.to_bytes(),
        public: secret.public().to_string(),
    })?)
}

fn load_or_create(
    directory: &PrivateDirectory,
    name: &str,
    purpose: &str,
) -> Result<bmux_plugin_runtime::rt::quic::SecretKey> {
    let name = CString::new(name)?;
    let bytes = if let Some(bytes) = directory.read_record(&name, KEY_LIMIT)? {
        bytes
    } else {
        directory.publish_record(&name, &generate(purpose)?)?
    };
    // Never include secret-bearing parser input in diagnostics.
    let record: KeyRecord =
        serde_json::from_slice(&bytes).map_err(|_| bmux_error::err!("invalid key record"))?;
    let secret = bmux_plugin_runtime::rt::quic::SecretKey::from_bytes(&record.secret);
    if record.version != 1
        || record.purpose != purpose
        || secret.public().to_string() != record.public
    {
        bail!("key record purpose/version/public key mismatch");
    }
    Ok(secret)
}

/// The one host key of this machine (per user state directory).
#[derive(Clone)]
pub struct HostKey(bmux_plugin_runtime::rt::quic::SecretKey);

impl std::fmt::Debug for HostKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HostKey({})", self.0.public())
    }
}

impl HostKey {
    /// Load this machine's host key, creating it on first use.
    ///
    /// # Errors
    ///
    /// Fails when `state_dir/connections` can't be opened as an owner-only
    /// directory, or when the key record can't be read or written, is
    /// malformed, or has the wrong version, purpose or public key.
    pub fn load_or_create(state_dir: &Path) -> Result<Self> {
        let root = storage::connections_dir(state_dir)?;
        let directory = PrivateDirectory::open(&root)?;
        load_or_create(&directory, "host.key", HOST_PURPOSE).map(Self)
    }

    /// Replace this machine's host key with a new one. Devices that pinned
    /// the old key no longer recognize this machine. The caller holds the
    /// [`HostLock`], so nothing hosts under the old key meanwhile.
    ///
    /// # Errors
    ///
    /// As [`Self::load_or_create`].
    pub fn replace(state_dir: &Path, _lock: &HostLock) -> Result<Self> {
        let root = storage::connections_dir(state_dir)?;
        let directory = PrivateDirectory::open(&root)?;
        directory.replace_record(c"host.key", &generate(HOST_PURPOSE)?)?;
        load_or_create(&directory, "host.key", HOST_PURPOSE).map(Self)
    }

    #[must_use]
    pub const fn secret(&self) -> &bmux_plugin_runtime::rt::quic::SecretKey {
        &self.0
    }

    #[must_use]
    pub fn public(&self) -> bmux_plugin_runtime::rt::quic::PublicKey {
        self.0.public()
    }

    /// This machine's host public key, without creating a host key when it
    /// has none (a machine that never hosted is no saved host's target).
    ///
    /// # Errors
    ///
    /// Fails when the connections directory can't be opened or read, or the
    /// key record there is malformed or isn't a host key.
    pub fn existing_public(
        state_dir: &Path,
    ) -> Result<Option<bmux_plugin_runtime::rt::quic::PublicKey>> {
        let root = storage::connections_dir(state_dir)?;
        let directory = PrivateDirectory::open(&root)?;
        let name = CString::new("host.key")?;
        let Some(bytes) = directory.read_record(&name, KEY_LIMIT)? else {
            return Ok(None);
        };
        let record: KeyRecord =
            serde_json::from_slice(&bytes).map_err(|_| bmux_error::err!("invalid key record"))?;
        let secret = bmux_plugin_runtime::rt::quic::SecretKey::from_bytes(&record.secret);
        if record.version != 1
            || record.purpose != HOST_PURPOSE
            || secret.public().to_string() != record.public
        {
            bail!("key record purpose/version/public key mismatch");
        }
        Ok(Some(secret.public()))
    }
}

/// Exclusive right to host on this machine; released on drop.
pub struct HostLock {
    _held: HeldLock,
}

impl HostLock {
    /// Take the host lock in `state_dir/connections`.
    ///
    /// # Errors
    ///
    /// Fails when another runtime of this user already hosts, or when
    /// `state_dir/connections` or its lock file can't be opened as owner-only.
    pub fn acquire(state_dir: &Path) -> Result<Self> {
        let root = storage::connections_dir(state_dir)?;
        let directory = PrivateDirectory::open(&root)?;
        let held = storage::try_lock(&directory, c"host.lock")?.context(
            "another bmux runtime on this machine is already hosting remote access; disable it there first",
        )?;
        Ok(Self { _held: held })
    }
}

/// This client profile's device key.
#[derive(Clone)]
pub struct DeviceKey(bmux_plugin_runtime::rt::quic::SecretKey);

impl std::fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DeviceKey({})", self.0.public())
    }
}

impl DeviceKey {
    /// Load the device key of client `profile`, creating it on first use: that
    /// of the state directory whose pairings `state_dir` uses
    /// ([`crate::pairings`]).
    ///
    /// # Errors
    ///
    /// Fails when `profile` isn't a valid file name component, when
    /// `state_dir/connections/devices` can't be opened as an owner-only
    /// directory, or when the key record can't be read or written, is
    /// malformed, or has the wrong version, purpose or public key.
    pub fn load_or_create(state_dir: &Path, profile: &str) -> Result<Self> {
        if !storage::valid_component(profile) {
            bail!("invalid client profile name");
        }
        let state_dir = crate::pairings::directory(state_dir)?;
        let (_, directory) = storage::private_subdirectory(&state_dir, "devices")?;
        load_or_create(&directory, &format!("{profile}.key"), DEVICE_PURPOSE).map(Self)
    }

    /// Whether `state_dir` itself has a device key of client `profile`.
    pub(crate) fn exists(state_dir: &Path, profile: &str) -> bool {
        let devices = state_dir.join("connections").join("devices");
        storage::exists(&devices.join(format!("{profile}.key")))
    }

    /// Give `to` the device key of `from`, unless it has one.
    pub(crate) fn copy(from: &Path, to: &Path, profile: &str) -> Result<()> {
        let name = CString::new(format!("{profile}.key"))?;
        let (_, source) = storage::private_subdirectory(from, "devices")?;
        let bytes = source
            .read_record(&name, KEY_LIMIT)?
            .context("there is no device key to copy")?;
        let (_, directory) = storage::private_subdirectory(to, "devices")?;
        directory.publish_record(&name, &bytes)?;
        load_or_create(&directory, &format!("{profile}.key"), DEVICE_PURPOSE).map(drop)
    }

    #[must_use]
    pub const fn secret(&self) -> &bmux_plugin_runtime::rt::quic::SecretKey {
        &self.0
    }

    #[must_use]
    pub fn public(&self) -> bmux_plugin_runtime::rt::quic::PublicKey {
        self.0.public()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_stable_separate_and_owner_only() {
        let root = switchy_fs::tempdir().unwrap();
        let host = HostKey::load_or_create(root.path()).unwrap();
        assert_eq!(
            HostKey::load_or_create(root.path()).unwrap().public(),
            host.public()
        );
        let device = DeviceKey::load_or_create(root.path(), "default").unwrap();
        assert_ne!(device.public(), host.public());
        let lock = HostLock::acquire(root.path()).unwrap();
        let replaced = HostKey::replace(root.path(), &lock).unwrap();
        assert_ne!(replaced.public(), host.public());
        assert_eq!(
            HostKey::load_or_create(root.path()).unwrap().public(),
            replaced.public()
        );
        assert_eq!(
            DeviceKey::load_or_create(root.path(), "default")
                .unwrap()
                .public(),
            device.public()
        );
        assert_ne!(
            DeviceKey::load_or_create(root.path(), "work")
                .unwrap()
                .public(),
            device.public()
        );
        assert!(DeviceKey::load_or_create(root.path(), "../x").is_err());
        assert!(switchy_fs::exists(root.path().join("connections/host.key")));
        assert!(switchy_fs::exists(
            root.path().join("connections/devices/default.key")
        ));
        // Simulated files have no permissions.
        #[cfg(all(unix, not(feature = "simulator")))]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| {
                std::fs::metadata(root.path().join(p))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777
            };
            assert_eq!(mode("connections"), 0o700);
            assert_eq!(mode("connections/host.key"), 0o600);
        }
        assert!(!format!("{host:?}").contains(&format!("{:?}", host.secret().to_bytes())));
    }

    #[test]
    fn tampered_purpose_is_rejected() {
        let root = switchy_fs::tempdir().unwrap();
        HostKey::load_or_create(root.path()).unwrap();
        let path = root.path().join("connections/host.key");
        let text = switchy_fs::sync::read_to_string(&path)
            .unwrap()
            .replace(HOST_PURPOSE, DEVICE_PURPOSE);
        switchy_fs::sync::write(&path, text).unwrap();
        assert!(HostKey::load_or_create(root.path()).is_err());
    }

    #[test]
    fn only_one_host_lock_at_a_time() {
        let root = switchy_fs::tempdir().unwrap();
        let lock = HostLock::acquire(root.path()).unwrap();
        assert!(HostLock::acquire(root.path()).is_err());
        drop(lock);
        assert!(HostLock::acquire(root.path()).is_ok());
    }
}
