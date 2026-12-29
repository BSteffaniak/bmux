//! Host trust store: device key -> principal, name, state and revision.
//!
//! The in-memory map is the authority the connection path reads (no file IO,
//! no locks beyond a short `RwLock`). Every change is written through to redb
//! before it becomes visible, and published to subscribers (the listener's
//! live-connection registry).
use crate::trust_file::TrustFile;
use bmux_error::{Context, Result, bail};
use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use switchy_thread::sync::{
    Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use switchy_uuid::Uuid;

const DEVICES: TableDefinition<&str, &[u8]> = TableDefinition::new("devices");
/// The audit log (see `crate::audit`), keyed by a growing sequence number.
const AUDIT: TableDefinition<u64, &[u8]> = TableDefinition::new("audit");
const EVENT_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeviceState {
    Pending,
    Active,
    Revoked,
}

/// Who revoked a device. Cluster reconciliation re-admits a device the
/// cluster revoked (a member that left and rejoined), never one the owner
/// revoked by hand: only pairing it again clears that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RevokedBy {
    /// The owner, with `bmux remote revoke`.
    Owner,
    /// Cluster membership: the member left or was revoked.
    Cluster,
}

/// Remote role of a device's principal (held by the permissions plugin).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    Full,
    ViewOnly,
}

impl Role {
    /// As `bmux remote role` takes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::ViewOnly => "view-only",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    /// Device public key (Iroh endpoint id).
    pub key: String,
    pub principal: Uuid,
    /// Untrusted display label chosen at approval.
    pub name: String,
    pub state: DeviceState,
    /// Role last granted through this store (the permissions plugin is authoritative).
    pub role: Role,
    pub revision: u64,
    pub approved_at: Option<u64>,
    pub last_seen: Option<u64>,
    /// Who revoked the device, for a revoked one; `None` in records written
    /// before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_by: Option<RevokedBy>,
}

/// Published after a change is durable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustChange {
    /// The device must not connect any more.
    Revoked { key: String },
    /// The device's role changed; live connections keep running and every
    /// later request is checked against the new role.
    RoleChanged { key: String },
    /// A device became active.
    Activated { key: String },
}

pub struct TrustStore {
    // Fields drop in this order: `closed` relies on the database (and its file
    // lock) going before `events`.
    /// One user at a time, so nobody waits inside redb, whose own locks a simulation
    /// doesn't see. Taken after `devices`, by whoever needs both.
    database: Mutex<Database>,
    devices: RwLock<BTreeMap<String, Device>>,
    events: switchy_async::sync::broadcast::Sender<TrustChange>,
}

#[must_use]
pub fn now_secs() -> u64 {
    switchy_time::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

impl TrustStore {
    /// Open `directory/trust.redb`. The directory must be owner-only.
    ///
    /// # Errors
    ///
    /// Fails when the database file can't be created (or is a link, on Unix)
    /// or opened, its tables can't be created or read, or it holds a malformed
    /// device record or one stored under another key.
    pub fn open(directory: &Path) -> Result<Self> {
        let path = directory.join("trust.redb");
        match switchy_fs::sync::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                create_database(directory, &path).context("create trust store")?;
            }
            _ => {}
        }
        // Whether this store made the file or one interrupted before it could do this: without
        // its name on the disk, a power cut could take the store away whole, with the
        // devices already paired (redb syncs only the file).
        crate::storage::sync_directory(directory).context("sync trust store directory")?;
        let file = TrustFile::open(&path).context("open trust store file")?;
        let database = Database::builder()
            .create_with_backend(file)
            .context("open trust store")?;
        let mut devices = BTreeMap::new();
        {
            create_tables(&database)?;
            let read = database.begin_read()?;
            let table = read.open_table(DEVICES)?;
            for entry in table.iter()? {
                let (key, value) = entry?;
                let device: Device = serde_json::from_slice(value.value())
                    .map_err(|_| bmux_error::err!("invalid trust store record"))?;
                if device.key != key.value() {
                    bail!("trust store record key mismatch");
                }
                devices.insert(device.key.clone(), device);
            }
        }
        let (events, _) = switchy_async::sync::broadcast::channel(EVENT_CAPACITY);
        Ok(Self {
            database: Mutex::new(database),
            devices: RwLock::new(devices),
            events,
        })
    }

    pub fn subscribe(&self) -> switchy_async::sync::broadcast::Receiver<TrustChange> {
        self.events.subscribe()
    }

    /// Resolves once this store is dropped by everything that shares it and
    /// its file can be opened again (one open store holds the file's lock).
    /// Does not keep the store open itself.
    pub fn closed(&self) -> impl Future<Output = ()> + Send + use<> {
        use switchy_async::sync::broadcast::error::RecvError;

        let mut changes = self.subscribe();
        async move { while !matches!(changes.recv().await, Err(RecvError::Closed)) {} }
    }

    fn read(&self) -> RwLockReadGuard<'_, BTreeMap<String, Device>> {
        self.devices.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn database(&self) -> MutexGuard<'_, Database> {
        self.database.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The device map under the write lock, with the database: every change
    /// reads and writes through it, so no change works from a stale copy.
    fn locked(&self) -> Locked<'_> {
        Locked {
            devices: self.devices.write().unwrap_or_else(PoisonError::into_inner),
            store: self,
        }
    }

    /// Change the device stored under `key`: `f` sees the current record, read
    /// under the write lock, and returns whether it changed it. A change is
    /// written through before the lock is released, so concurrent updates
    /// never undo each other. Returns the record as stored afterwards.
    ///
    /// # Errors
    ///
    /// Fails when `key` isn't a known device, when `f` fails (nothing is
    /// written), or when the database write fails.
    pub fn update(&self, key: &str, f: impl FnOnce(&mut Device) -> Result<bool>) -> Result<Device> {
        let mut locked = self.locked();
        let mut device = locked.devices.get(key).cloned().context("unknown device")?;
        if f(&mut device)? {
            locked.put(device.clone())?;
        }
        drop(locked);
        Ok(device)
    }

    fn publish(&self, change: TrustChange) {
        // No subscriber is fine (no listener running).
        let _ = self.events.send(change);
    }

    /// The principal of an active device, the only check on the connection path.
    pub fn active_principal(&self, key: &str) -> Option<Uuid> {
        self.read()
            .get(key)
            .filter(|device| device.state == DeviceState::Active)
            .map(|device| device.principal)
    }

    pub fn get(&self, key: &str) -> Option<Device> {
        self.read().get(key).cloned()
    }

    pub fn list(&self) -> Vec<Device> {
        self.read().values().cloned().collect()
    }

    /// Resolve a device by its key or a unique key prefix (8 or more hex
    /// digits), its principal (a UUID), or otherwise its exact name. Names
    /// never look like keys or UUIDs (see [`Self::stage_pending_as`]), so a
    /// device cannot name itself after another's key.
    ///
    /// # Errors
    ///
    /// Fails when no device matches `selector`, or when several do.
    pub fn find(&self, selector: &str) -> Result<Device> {
        let devices = self.list();
        if key_like(selector) {
            let selector = selector.to_ascii_lowercase();
            let matched: Vec<_> = devices
                .iter()
                .filter(|device| device.key.starts_with(&selector))
                .collect();
            return match matched.as_slice() {
                [device] => Ok((*device).clone()),
                [] => bail!("no paired device has a key starting with '{selector}'"),
                _ => bail!("several devices match '{selector}'; use more of the key"),
            };
        }
        let principal = Uuid::parse_str(selector).ok();
        let named: Vec<_> = devices
            .iter()
            .filter(|device| {
                principal.map_or_else(
                    || device.name == selector,
                    |principal| device.principal == principal,
                )
            })
            .collect();
        match named.as_slice() {
            [device] => Ok((*device).clone()),
            [] => bail!("no paired device matches '{selector}'"),
            _ => bail!("several devices match '{selector}'; use the device key"),
        }
    }

    /// Step 1 of approval: write the device `pending` with a fresh principal.
    ///
    /// # Errors
    ///
    /// Fails when `key` is already an active device or the database write fails.
    /// A `name` another device holds becomes the first free `name-2`, `name-3`, ...
    pub fn stage_pending(&self, key: &str, name: &str, role: Role) -> Result<Device> {
        self.stage_pending_as(key, name, role, Uuid::new_v4())
    }

    /// Step 1 of approval with a principal the caller chose.
    ///
    /// # Errors
    ///
    /// As [`Self::stage_pending`].
    pub fn stage_pending_as(
        &self,
        key: &str,
        name: &str,
        role: Role,
        principal: Uuid,
    ) -> Result<Device> {
        let mut locked = self.locked();
        let existing = locked.devices.get(key);
        if existing.is_some_and(|device| device.state == DeviceState::Active) {
            bail!("this device is already paired; revoke it first to pair again");
        }
        let revision = existing.map_or(1, |device| device.revision + 1);
        let name = free_name(&locked.devices, key, &unambiguous_name(name));
        // A fresh record: pairing again clears who revoked it.
        let device = Device {
            key: key.to_owned(),
            principal,
            name,
            state: DeviceState::Pending,
            role,
            revision,
            approved_at: None,
            last_seen: None,
            revoked_by: None,
        };
        locked.put(device.clone())?;
        drop(locked);
        Ok(device)
    }

    /// Step 3 of approval: the grant is committed, so the device becomes usable.
    ///
    /// # Errors
    ///
    /// Fails when `key` isn't a known device, isn't pending, or the database
    /// write fails.
    pub fn activate(&self, key: &str) -> Result<Device> {
        let device = self.update(key, |device| {
            if device.state != DeviceState::Pending {
                bail!("device is not pending");
            }
            device.state = DeviceState::Active;
            device.revision += 1;
            device.approved_at = Some(now_secs());
            Ok(true)
        })?;
        self.publish(TrustChange::Activated {
            key: key.to_owned(),
        });
        Ok(device)
    }

    /// Drop a pending device whose approval did not complete.
    ///
    /// # Errors
    ///
    /// Fails when the database write fails.
    pub fn discard_pending(&self, key: &str) -> Result<()> {
        let mut locked = self.locked();
        if locked
            .devices
            .get(key)
            .is_some_and(|device| device.state == DeviceState::Pending)
        {
            locked.remove(key)?;
        }
        drop(locked);
        Ok(())
    }

    /// Revoke: the device can no longer connect and live connections close.
    /// `by` records who revoked it (see [`RevokedBy`]).
    ///
    /// # Errors
    ///
    /// Fails when `key` isn't a known device or the database write fails.
    pub fn revoke(&self, key: &str, by: RevokedBy) -> Result<Device> {
        let device = self.update(key, |device| {
            device.state = DeviceState::Revoked;
            device.revoked_by = Some(by);
            device.revision += 1;
            Ok(true)
        })?;
        self.publish(TrustChange::Revoked {
            key: key.to_owned(),
        });
        Ok(device)
    }

    /// Record a committed role change and publish it.
    ///
    /// # Errors
    ///
    /// Fails when `key` isn't a known device, isn't active, or the database
    /// write fails.
    pub fn set_role(&self, key: &str, role: Role) -> Result<Device> {
        let device = self.update(key, |device| {
            if device.state != DeviceState::Active {
                bail!("device is not active");
            }
            device.role = role;
            device.revision += 1;
            Ok(true)
        })?;
        self.publish(TrustChange::RoleChanged {
            key: key.to_owned(),
        });
        Ok(device)
    }

    /// Note a successful connection of the device admitted as `principal`
    /// (best effort). Only `last_seen` changes, and only while the device is
    /// still active as that principal: a connection admitted just before a
    /// revocation or a new pairing never writes over it.
    pub fn touch(&self, key: &str, principal: Uuid) {
        let _ = self.update(key, |device| {
            if device.state != DeviceState::Active || device.principal != principal {
                return Ok(false);
            }
            device.last_seen = Some(now_secs());
            Ok(true)
        });
    }

    /// Append `event` to the audit log, dropping the oldest entries beyond
    /// [`crate::audit::CAPACITY`]. Best effort: a failure is logged only.
    pub fn record(&self, event: &crate::audit::Event) {
        if let Err(error) = self.append(event) {
            switchy_log::warn!("audit log write failed: {error:#}");
        }
    }

    fn append(&self, event: &crate::audit::Event) -> Result<()> {
        let database = self.database();
        let write = database.begin_write()?;
        {
            let mut table = write.open_table(AUDIT)?;
            let next = table.last()?.map_or(0, |(key, _)| key.value() + 1);
            table.insert(next, serde_json::to_vec(event)?.as_slice())?;
            while table.len()? > crate::audit::CAPACITY {
                if table.pop_first()?.is_none() {
                    break;
                }
            }
        }
        write.commit()?;
        drop(database);
        Ok(())
    }

    /// The newest `limit` audit events, oldest first. Unreadable entries
    /// are skipped.
    ///
    /// # Errors
    ///
    /// Fails when the audit table can't be read.
    pub fn audit(&self, limit: usize) -> Result<Vec<crate::audit::Event>> {
        let database = self.database();
        let read = database.begin_read()?;
        let table = read.open_table(AUDIT)?;
        let mut events = Vec::new();
        for entry in table.iter()?.rev().take(limit) {
            let (_, value) = entry?;
            if let Ok(event) = serde_json::from_slice(value.value()) {
                events.push(event);
            }
        }
        drop((table, read));
        drop(database);
        events.reverse();
        Ok(events)
    }

    /// Finish what was interrupted between granting a role and recording it here.
    /// `granted` is the role a principal is held to, so it wins: a pending device
    /// with one becomes active, one without is removed, and an active device whose
    /// recorded role differs gets the one it is held to.
    ///
    /// # Errors
    ///
    /// Fails when `granted` fails or a device can't be activated, changed, or
    /// removed.
    pub fn recover(&self, granted: impl Fn(Uuid) -> Result<Option<Role>>) -> Result<()> {
        for device in self.list() {
            if device.state == DeviceState::Revoked {
                continue;
            }
            let role = granted(device.principal)?;
            if device.state == DeviceState::Pending {
                if role.is_none() {
                    self.discard_pending(&device.key)?;
                    continue;
                }
                self.activate(&device.key)?;
            }
            if let Some(role) = role
                && role != device.role
            {
                self.set_role(&device.key, role)?;
            }
        }
        Ok(())
    }
}

/// Make an empty database under a name of its own in `directory`, and only then call it
/// `path`: redb refuses a file whose creation was interrupted, which would keep the host from
/// ever starting again.
fn create_database(directory: &Path, path: &Path) -> Result<()> {
    let temporary = directory.join(format!(".trust-{}.redb", Uuid::new_v4()));
    let created = (|| -> Result<()> {
        let database = Database::builder().create_with_backend(TrustFile::create(&temporary)?)?;
        create_tables(&database)?;
        drop(database);
        match switchy_fs::sync::rename_noreplace(&temporary, path) {
            // Another store was made meanwhile: that one is it.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                switchy_fs::sync::remove_file(&temporary)?;
            }
            renamed => renamed?,
        }
        Ok(())
    })();
    if created.is_err() {
        let _ = switchy_fs::sync::remove_file(&temporary);
    }
    created
}

fn create_tables(database: &Database) -> Result<()> {
    let write = database.begin_write()?;
    write.open_table(DEVICES)?;
    write.open_table(AUDIT)?;
    write.commit()?;
    Ok(())
}

/// The device map and database under the store's write lock.
struct Locked<'a> {
    devices: RwLockWriteGuard<'a, BTreeMap<String, Device>>,
    store: &'a TrustStore,
}

impl Locked<'_> {
    /// Persist `device`, then update memory (still under the lock).
    fn put(&mut self, device: Device) -> Result<()> {
        let database = self.store.database();
        let write = database.begin_write()?;
        {
            let mut table = write.open_table(DEVICES)?;
            table.insert(device.key.as_str(), serde_json::to_vec(&device)?.as_slice())?;
        }
        write.commit()?;
        drop(database);
        self.devices.insert(device.key.clone(), device);
        Ok(())
    }

    /// Remove `key` from the database, then from memory.
    fn remove(&mut self, key: &str) -> Result<()> {
        let database = self.store.database();
        let write = database.begin_write()?;
        {
            let mut table = write.open_table(DEVICES)?;
            table.remove(key)?;
        }
        write.commit()?;
        drop(database);
        self.devices.remove(key);
        Ok(())
    }
}

/// Whether `text` reads as a device key or a prefix of one: 8 or more hex
/// digits.
fn key_like(text: &str) -> bool {
    text.len() >= 8 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// `name`, unless selectors would read it as a key or a principal: then
/// `device-<name>`, so no device is named after another's key.
fn unambiguous_name(name: &str) -> String {
    if key_like(name) || Uuid::parse_str(name).is_ok() {
        format!("device-{name}")
    } else {
        name.to_owned()
    }
}

/// `name`, or when another device that isn't revoked holds it (a phone paired
/// again after its data was cleared, two phones of the same model), the first
/// free `name-2`, `name-3`, ...
fn free_name(devices: &BTreeMap<String, Device>, key: &str, name: &str) -> String {
    let taken = |candidate: &str| {
        devices.values().any(|device| {
            device.name == candidate && device.key != key && device.state != DeviceState::Revoked
        })
    };
    if !taken(name) {
        return name.to_owned();
    }
    // One of the first `devices.len() + 1` numbers is free.
    (2..=devices.len() + 2)
        .map(|n| format!("{name}-{n}"))
        .find(|candidate| !taken(candidate))
        .unwrap_or_else(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> String {
        bmux_plugin_runtime::rt::quic::SecretKey::from_bytes(&[n; 32])
            .public()
            .to_string()
    }

    #[test]
    fn approval_transition_persists_and_reloads() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = TrustStore::open(root.path()).unwrap();
        let pending = store.stage_pending(&key(1), "laptop", Role::Full).unwrap();
        assert_eq!(pending.state, DeviceState::Pending);
        assert_eq!(store.active_principal(&key(1)), None);
        let active = store.activate(&key(1)).unwrap();
        assert_eq!(store.active_principal(&key(1)), Some(pending.principal));
        assert!(active.approved_at.is_some());
        drop(store);
        let reopened = TrustStore::open(root.path()).unwrap();
        assert_eq!(reopened.get(&key(1)).unwrap(), active);
        assert_eq!(reopened.find("laptop").unwrap().key, key(1));
        assert_eq!(reopened.find(&key(1)[..10]).unwrap().key, key(1));
        assert!(reopened.find("nope").is_err());
        assert!(
            reopened
                .stage_pending(&key(1), "again", Role::Full)
                .is_err()
        );
        // Another device asking for a taken name gets the next free one.
        assert_eq!(
            reopened
                .stage_pending(&key(2), "laptop", Role::Full)
                .unwrap()
                .name,
            "laptop-2"
        );
        reopened.activate(&key(2)).unwrap();
        assert_eq!(
            reopened
                .stage_pending(&key(3), "laptop", Role::Full)
                .unwrap()
                .name,
            "laptop-3"
        );
        // A revoked device's name is free again.
        reopened.revoke(&key(1), RevokedBy::Owner).unwrap();
        assert_eq!(
            reopened
                .stage_pending(&key(4), "laptop", Role::Full)
                .unwrap()
                .name,
            "laptop"
        );
    }

    #[test]
    fn selectors_read_keys_and_principals_before_names() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = TrustStore::open(root.path()).unwrap();
        let real = store.stage_pending(&key(1), "laptop", Role::Full).unwrap();
        // A device naming itself after another's key prefix, or a principal.
        let prefix = key(1)[..12].to_owned();
        let squatter = store.stage_pending(&key(2), &prefix, Role::Full).unwrap();
        assert_eq!(squatter.name, format!("device-{prefix}"));
        let named_uuid = store
            .stage_pending(&key(3), &real.principal.to_string(), Role::Full)
            .unwrap();
        assert!(named_uuid.name.starts_with("device-"));
        assert_eq!(store.find(&prefix).unwrap().key, key(1));
        assert_eq!(
            store.find(&prefix.to_ascii_uppercase()).unwrap().key,
            key(1)
        );
        assert_eq!(store.find(&real.principal.to_string()).unwrap().key, key(1));
        assert_eq!(store.find(&squatter.name).unwrap().key, key(2));
        assert_eq!(store.find("laptop").unwrap().key, key(1));
        assert!(store.find("0000000000").is_err());
    }

    #[test]
    fn recovery_completes_or_discards_interrupted_approvals() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = TrustStore::open(root.path()).unwrap();
        let granted = store.stage_pending(&key(1), "a", Role::Full).unwrap();
        store.stage_pending(&key(2), "b", Role::ViewOnly).unwrap();
        drop(store);
        let store = TrustStore::open(root.path()).unwrap();
        store
            .recover(|principal| Ok((principal == granted.principal).then_some(Role::Full)))
            .unwrap();
        assert_eq!(store.active_principal(&key(1)), Some(granted.principal));
        assert!(store.get(&key(2)).is_none());
    }

    /// The power went between granting a new role and recording it: the device
    /// list must show what the device may do, not what it once could.
    #[test]
    fn recovery_records_the_role_a_device_is_held_to() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = TrustStore::open(root.path()).unwrap();
        for n in 1..=3 {
            store.stage_pending(&key(n), "a", Role::ViewOnly).unwrap();
            store.activate(&key(n)).unwrap();
        }
        let promoted = store.get(&key(1)).unwrap().principal;
        let ungranted = store.get(&key(2)).unwrap().principal;
        store.revoke(&key(3), RevokedBy::Owner).unwrap();
        store
            .recover(|principal| {
                Ok(if principal == ungranted {
                    None
                } else {
                    Some(Role::Full)
                })
            })
            .unwrap();
        let promoted_now = store.get(&key(1)).unwrap();
        assert_eq!(promoted_now.role, Role::Full);
        assert_eq!(promoted_now.principal, promoted);
        assert_eq!(store.get(&key(2)).unwrap().role, Role::ViewOnly);
        assert_eq!(store.get(&key(3)).unwrap().state, DeviceState::Revoked);
    }

    #[test]
    fn audit_log_is_bounded_and_persists() {
        use crate::audit::{CAPACITY, Event, Kind};
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = TrustStore::open(root.path()).unwrap();
        assert_eq!(store.audit(10).unwrap(), Vec::new());
        for n in 0..CAPACITY + 5 {
            store.record(
                &Event::new(Kind::Connected)
                    .key(&key(1))
                    .detail(n.to_string()),
            );
        }
        drop(store);
        let store = TrustStore::open(root.path()).unwrap();
        let all = store.audit(usize::MAX).unwrap();
        assert_eq!(all.len() as u64, CAPACITY);
        assert_eq!(all.first().unwrap().detail.as_deref(), Some("5"));
        let newest = store.audit(2).unwrap();
        let details: Vec<_> = newest.iter().map(|e| e.detail.clone().unwrap()).collect();
        assert_eq!(
            details,
            [(CAPACITY + 3).to_string(), (CAPACITY + 4).to_string()]
        );
    }

    #[test]
    fn touch_never_undoes_a_revocation_or_a_role_change() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = TrustStore::open(root.path()).unwrap();
        let admitted = store.stage_pending(&key(1), "a", Role::Full).unwrap();
        store.activate(&key(1)).unwrap();
        store.touch(&key(1), admitted.principal);
        assert!(store.get(&key(1)).unwrap().last_seen.is_some());
        store.set_role(&key(1), Role::ViewOnly).unwrap();
        store.touch(&key(1), admitted.principal);
        assert_eq!(store.get(&key(1)).unwrap().role, Role::ViewOnly);
        let revoked = store.revoke(&key(1), RevokedBy::Owner).unwrap();
        store.touch(&key(1), admitted.principal);
        assert_eq!(store.get(&key(1)).unwrap(), revoked);
        // Paired again: a connection admitted as the old principal writes nothing.
        store.stage_pending(&key(1), "a", Role::Full).unwrap();
        let again = store.activate(&key(1)).unwrap();
        assert_eq!(again.revoked_by, None);
        store.touch(&key(1), admitted.principal);
        assert_eq!(store.get(&key(1)).unwrap(), again);
    }

    #[tokio::test]
    async fn a_closed_store_can_be_opened_again() {
        for _ in 0..20 {
            let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
            let store = std::sync::Arc::new(TrustStore::open(root.path()).unwrap());
            let closed = store.closed();
            let writing = std::sync::Arc::clone(&store);
            // simulation-safe: a unit test of the store's own lock, outside any simulation.
            let writer = std::thread::spawn(move || {
                writing.stage_pending(&key(1), "a", Role::Full).unwrap();
                writing.activate(&key(1)).unwrap();
            });
            drop(store);
            closed.await;
            let reopened = TrustStore::open(root.path()).unwrap();
            assert!(reopened.active_principal(&key(1)).is_some());
            writer.join().unwrap();
        }
    }

    #[test]
    fn concurrent_touches_never_bring_back_a_revoked_device() {
        for _ in 0..20 {
            let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
            let store = std::sync::Arc::new(TrustStore::open(root.path()).unwrap());
            let admitted = store.stage_pending(&key(1), "a", Role::Full).unwrap();
            store.activate(&key(1)).unwrap();
            let start = std::sync::Arc::new(std::sync::Barrier::new(5));
            let touching: Vec<_> = (0..4)
                .map(|_| {
                    let (store, start) =
                        (std::sync::Arc::clone(&store), std::sync::Arc::clone(&start));
                    // simulation-safe: a unit test of the store's own lock, outside any simulation.
                    std::thread::spawn(move || {
                        start.wait();
                        for _ in 0..25 {
                            store.touch(&key(1), admitted.principal);
                        }
                    })
                })
                .collect();
            start.wait();
            store.set_role(&key(1), Role::ViewOnly).unwrap();
            store.revoke(&key(1), RevokedBy::Owner).unwrap();
            for thread in touching {
                thread.join().unwrap();
            }
            let device = store.get(&key(1)).unwrap();
            assert_eq!(device.state, DeviceState::Revoked);
            assert_eq!(device.role, Role::ViewOnly);
            assert_eq!(store.active_principal(&key(1)), None);
            drop(store);
            // What reached the database agrees.
            let reopened = TrustStore::open(root.path()).unwrap();
            assert_eq!(reopened.get(&key(1)).unwrap(), device);
        }
    }

    #[test]
    fn revocation_and_role_changes_publish_events() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = TrustStore::open(root.path()).unwrap();
        let mut events = store.subscribe();
        store.stage_pending(&key(1), "a", Role::Full).unwrap();
        store.activate(&key(1)).unwrap();
        assert_eq!(
            events.try_recv().unwrap(),
            TrustChange::Activated { key: key(1) }
        );
        let changed = store.set_role(&key(1), Role::ViewOnly).unwrap();
        assert_eq!(changed.role, Role::ViewOnly);
        assert_eq!(
            events.try_recv().unwrap(),
            TrustChange::RoleChanged { key: key(1) }
        );
        let revoked = store.revoke(&key(1), RevokedBy::Owner).unwrap();
        assert!(revoked.revision > changed.revision);
        assert_eq!(
            events.try_recv().unwrap(),
            TrustChange::Revoked { key: key(1) }
        );
        assert_eq!(store.active_principal(&key(1)), None);
        drop(store);
        let store = TrustStore::open(root.path()).unwrap();
        assert_eq!(store.get(&key(1)).unwrap().state, DeviceState::Revoked);
        // A revoked device may pair again, as a new principal.
        let again = store.stage_pending(&key(1), "a", Role::Full).unwrap();
        assert_ne!(again.principal, revoked.principal);
    }
}
