//! Versioned snapshot contract for the tabs plugin's durable arrangement data.
//! Capture the owner storage, not a live-context projection: temporarily absent
//! resources must survive export and partial restore.
use super::parse_stored_tab_order_value;
use crate::TabsHost;
use bmux_plugin::HostRuntimeApi;
use bmux_plugin_sdk::{
    PluginEventKind, PluginHostServices, StatefulPlugin, StatefulPluginError, StatefulPluginHandle,
    StatefulPluginResult, StatefulPluginSnapshot, StorageGetRequest, StorageSetRequest,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use switchy_thread::sync::Arc;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub orders: BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>>,
    pub pending: BTreeMap<switchy_uuid::Uuid, switchy_uuid::Uuid>,
}

impl State {
    /// Add what `saved` has and this does not: the tabs here keep their
    /// places, and the saved ones follow in their order. If every tab here was
    /// saved too, the others only went missing: each returns beside the tab it
    /// was saved beside, after the one before it or before the next one that is
    /// here. A tab named in a
    /// workspace it is not in is not shown there. A saved move that was not
    /// finished goes on only for a tab that has no place here.
    fn add(&mut self, saved: Self) {
        for (tab, workspace) in saved.pending {
            if !self.orders.values().any(|order| order.contains(&tab)) {
                self.pending.entry(tab).or_insert(workspace);
            }
        }
        for (workspace, tabs) in saved.orders {
            let order = self.orders.entry(workspace).or_default();
            let only_missing = order.iter().all(|tab| tabs.contains(tab));
            for (place, tab) in tabs.iter().enumerate() {
                if order.contains(tab) {
                    continue;
                }
                if !only_missing {
                    order.push(*tab);
                    continue;
                }
                let here = |tab: &switchy_uuid::Uuid| order.iter().position(|id| id == tab);
                // The one before it was saved here just now, unless it is the first.
                let at = place
                    .checked_sub(1)
                    .and_then(|before| here(&tabs[before]))
                    .map(|before| before + 1)
                    .or_else(|| tabs[place + 1..].iter().find_map(here))
                    .unwrap_or(order.len());
                order.insert(at, *tab);
            }
        }
    }
}

/// State of the in-memory arrangement cache.
#[derive(Clone, Debug, Default)]
pub enum CachedArrangement {
    /// Not yet loaded from storage.
    #[default]
    Cold,
    /// Loaded from storage and confirmed absent (legacy pre-migration mode).
    Legacy,
    /// Loaded or written `tabs.arrangements.v2` state.
    Loaded(State),
}

/// In-memory write-through cache for `tabs.arrangements.v2`, owned per
/// activation on [`TabsHost`]. Eliminates repeated blocking disk reads and OS
/// file-lock probes on read-only tab-switch observer events.
#[derive(Default)]
pub struct ArrangementCache {
    state: switchy_thread::sync::RwLock<Versioned>,
}

/// The cached arrangement and how often it was replaced or forgotten, which
/// tells a read of storage whether what it read is still the latest.
#[derive(Default)]
struct Versioned {
    generation: u64,
    arrangement: CachedArrangement,
}

impl ArrangementCache {
    pub fn get(&self) -> CachedArrangement {
        self.state
            .read()
            .map_or(CachedArrangement::Cold, |guard| guard.arrangement.clone())
    }

    /// Hold `state`, which was just written.
    pub fn set(&self, state: Option<State>) {
        if let Ok(mut guard) = self.state.write() {
            guard.generation += 1;
            guard.arrangement = state.map_or(CachedArrangement::Legacy, CachedArrangement::Loaded);
        }
    }

    /// Forget what is held: another instance may have written since.
    pub fn forget(&self) {
        if let Ok(mut guard) = self.state.write() {
            guard.generation += 1;
            guard.arrangement = CachedArrangement::Cold;
        }
    }

    fn generation(&self) -> u64 {
        self.state.read().map_or(0, |guard| guard.generation)
    }

    /// Hold `state`, read from storage since `generation`, unless a write or
    /// [`Self::forget`] came between.
    fn set_read(&self, generation: u64, state: Option<State>) {
        if let Ok(mut guard) = self.state.write()
            && guard.generation == generation
        {
            guard.arrangement = state.map_or(CachedArrangement::Legacy, CachedArrangement::Loaded);
        }
    }

    /// Returns `Some(true)` if cached state has pending transfers,
    /// `Some(false)` if cached state has no pending transfers (or legacy mode),
    /// or `None` if the cache has not been populated yet.
    pub fn has_pending(&self) -> Option<bool> {
        let guard = self.state.read().ok()?;
        let pending = match &guard.arrangement {
            CachedArrangement::Cold => None,
            CachedArrangement::Legacy => Some(false),
            CachedArrangement::Loaded(state) => Some(!state.pending.is_empty()),
        };
        drop(guard);
        pending
    }

    /// Fast-path lookup of a single workspace's order from the cache.
    /// Returns `Some(order)` only when the arrangement authority is cached in
    /// memory; returns `None` when cold or in legacy mode.
    pub fn order_for_workspace(
        &self,
        workspace_id: switchy_uuid::Uuid,
    ) -> Option<Vec<switchy_uuid::Uuid>> {
        let guard = self.state.read().ok()?;
        let order = match &guard.arrangement {
            CachedArrangement::Loaded(state) => {
                Some(state.orders.get(&workspace_id).cloned().unwrap_or_default())
            }
            CachedArrangement::Cold | CachedArrangement::Legacy => None,
        };
        drop(guard);
        order
    }
}

fn state_key() -> bmux_plugin_sdk::StorageKey {
    bmux_plugin_sdk::storage_key!("tabs.arrangements.v2")
}

pub fn read_state(caller: &impl HostRuntimeApi) -> Result<Option<State>, String> {
    if let Some(bytes) = caller
        .storage_get(&StorageGetRequest::new(state_key()))
        .map_err(|error| error.to_string())?
        .value
    {
        return decode_state(&bytes).map(Some);
    }
    caller
        .storage_get(&StorageGetRequest::new(key()))
        .map_err(|error| error.to_string())?
        .value
        .map(|bytes| {
            decode(&bytes).map(|orders| State {
                orders,
                pending: BTreeMap::new(),
            })
        })
        .transpose()
}

fn decode_state(bytes: &[u8]) -> Result<State, String> {
    let state: State = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    decode(&serde_json::to_vec(&state.orders).map_err(|error| error.to_string())?)?;
    Ok(state)
}

pub fn read_state_cached(
    states: &TabsHost,
    caller: &impl HostRuntimeApi,
) -> Result<Option<State>, String> {
    match states.arrangement_cache.get() {
        CachedArrangement::Loaded(state) => return Ok(Some(state)),
        CachedArrangement::Legacy => return Ok(None),
        CachedArrangement::Cold => {}
    }
    let generation = states.arrangement_cache.generation();
    let loaded = read_state(caller)?;
    states
        .arrangement_cache
        .set_read(generation, loaded.clone());
    Ok(loaded)
}

pub fn write_state(caller: &impl HostRuntimeApi, state: &State) -> Result<(), String> {
    caller
        .storage_set(&StorageSetRequest::new(
            state_key(),
            serde_json::to_vec(state).map_err(|error| error.to_string())?,
        ))
        .map_err(|error| error.to_string())
}

pub fn write_state_cached(
    states: &TabsHost,
    caller: &impl HostRuntimeApi,
    state: &State,
) -> Result<(), String> {
    write_state(caller, state)?;
    states.arrangement_cache.set(Some(state.clone()));
    states.signal_snapshot_change();
    states.note_stored_change();
    Ok(())
}

pub const ID: PluginEventKind = PluginEventKind::from_static("bmux.tabs/arrangements");
fn key() -> bmux_plugin_sdk::StorageKey {
    bmux_plugin_sdk::storage_key!("tabs.arrangements.v1")
}

pub fn read(
    caller: &impl HostRuntimeApi,
) -> Result<Option<BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>>>, String> {
    read_state(caller).map(|state| state.map(|state| state.orders))
}

pub fn read_cached(
    states: &TabsHost,
    caller: &impl HostRuntimeApi,
) -> Result<Option<BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>>>, String> {
    read_state_cached(states, caller).map(|state| state.map(|state| state.orders))
}

fn decode(bytes: &[u8]) -> Result<BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>>, String> {
    let orders: BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>> =
        serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid tab arrangements: {error}"))?;
    for order in orders.values() {
        let mut ids = std::collections::BTreeSet::new();
        if order.iter().any(|id| !ids.insert(*id)) {
            return Err("duplicate tab reference in arrangement".into());
        }
    }
    Ok(orders)
}

pub fn write(
    states: &TabsHost,
    caller: &impl HostRuntimeApi,
    orders: &BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>>,
) -> Result<(), String> {
    let mut state = read_state_cached(states, caller)?.unwrap_or_default();
    state.orders = orders.clone();
    write_state_cached(states, caller, &state)
}

/// Switch the installation to the arrangement authority on first activation
/// and register the `bmux.tabs/arrangements` snapshot participant. A restored
/// snapshot wakes `recovery`, which completes pending placements and
/// republishes the tab list.
///
/// Synchronous storage and filesystem work: activation runs it on the
/// blocking pool.
pub fn activate(
    caller: PluginHostServices,
    data_dir: &str,
    registry: Arc<TabsHost>,
    recovery: Arc<switchy_async::sync::Notify>,
) -> Result<StatefulPluginHandle, String> {
    {
        let _guard = registry.lock_order_blocking()?;
        if let Some(existing) = read_state(&caller)? {
            registry.arrangement_cache.set(Some(existing));
        } else {
            let root = std::path::Path::new(data_dir).join("plugin-storage/bmux.tabs");
            let mut orders = BTreeMap::new();
            let mut legacy = None;
            if crate::storage_migration::exists(&root).map_err(|error| error.to_string())? {
                for entry in
                    switchy_fs::sync::read_dir_sorted(root).map_err(|error| error.to_string())?
                {
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else { continue };
                    if name == "tabs.order.bin" {
                        legacy = Some(parse_stored_tab_order_value(
                            switchy_fs::sync::read(entry.path())
                                .map_err(|error| error.to_string())?,
                        )?);
                    } else if let Some(id) = name
                        .strip_prefix("tabs.order.")
                        .and_then(|name| name.strip_suffix(".bin"))
                    {
                        let id =
                            switchy_uuid::Uuid::parse_str(id).map_err(|error| error.to_string())?;
                        orders.insert(
                            id,
                            parse_stored_tab_order_value(
                                switchy_fs::sync::read(entry.path())
                                    .map_err(|error| error.to_string())?,
                            )?,
                        );
                    }
                }
            }
            if let Some(legacy) = legacy {
                orders.entry(switchy_uuid::Uuid::nil()).or_insert(legacy);
            }
            // One commit switches authority. Old files remain untouched for
            // interruption recovery and are never consulted after this commit.
            write(&registry, &caller, &orders)?;
        }
    }
    Ok(StatefulPluginHandle::new(Arrangements {
        caller,
        states: registry,
        recovery,
    }))
}

fn snapshot_state(snapshot: &StatefulPluginSnapshot) -> Result<State, String> {
    match snapshot.version {
        1 => decode(&snapshot.bytes).map(|orders| State {
            orders,
            pending: BTreeMap::new(),
        }),
        2 => decode_state(&snapshot.bytes),
        version => Err(format!("unsupported arrangement version {version}")),
    }
}

/// Add what `saved` has and the stored state does not (see [`State::add`]).
///
/// # Errors
/// The stored state cannot be locked, read or written.
pub fn add_saved(
    states: &TabsHost,
    caller: &impl HostRuntimeApi,
    saved: State,
) -> Result<(), String> {
    let _guard = states.lock_order_blocking()?;
    let mut state = read_state_cached(states, caller)?.unwrap_or_default();
    state.add(saved);
    write_state_cached(states, caller, &state)
}

struct Arrangements {
    caller: PluginHostServices,
    states: Arc<TabsHost>,
    /// Wakes the catalog observer, which completes pending placements and
    /// republishes the tab list.
    recovery: Arc<switchy_async::sync::Notify>,
}

impl StatefulPlugin for Arrangements {
    fn id(&self) -> PluginEventKind {
        ID
    }
    fn restore_dependencies(&self) -> Vec<PluginEventKind> {
        // The workspaces first: restoring wakes the observer, which moves tabs
        // out of workspaces that do not exist.
        vec![
            PluginEventKind::from_static("bmux.contexts/context-state"),
            PluginEventKind::from_static("bmux.workspaces/catalog"),
        ]
    }

    fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
        let _guard = self.states.lock_order_blocking().map_err(|details| {
            StatefulPluginError::SnapshotFailed {
                plugin: ID.as_str().into(),
                details,
            }
        })?;
        let orders = read_state_cached(&self.states, &self.caller)
            .and_then(|value| value.ok_or_else(|| "arrangement authority missing".into()))
            .map_err(|details| StatefulPluginError::SnapshotFailed {
                plugin: ID.as_str().into(),
                details,
            })?;
        let bytes =
            serde_json::to_vec(&orders).map_err(|error| StatefulPluginError::SnapshotFailed {
                plugin: ID.as_str().into(),
                details: error.to_string(),
            })?;
        Ok(StatefulPluginSnapshot::new(ID, 2, bytes))
    }
    fn validate_snapshot(&self, snapshot: &StatefulPluginSnapshot) -> StatefulPluginResult<()> {
        if !matches!(snapshot.version, 1 | 2) {
            return Err(StatefulPluginError::UnsupportedVersion {
                plugin: ID.as_str().into(),
                version: snapshot.version,
                expected: vec![1, 2],
            });
        }
        snapshot_state(snapshot)
            .map(|_| ())
            .map_err(|details| StatefulPluginError::RestoreFailed {
                plugin: ID.as_str().into(),
                details,
            })
    }
    fn restore_snapshot(&self, snapshot: StatefulPluginSnapshot) -> StatefulPluginResult<()> {
        self.validate_snapshot(&snapshot)?;
        snapshot_state(&snapshot)
            .and_then(|saved| add_saved(&self.states, &self.caller, saved))
            .map_err(|details| StatefulPluginError::RestoreFailed {
                plugin: ID.as_str().into(),
                details,
            })?;
        // Completing restored placements calls other plugins, which this
        // synchronous participant cannot await: the catalog observer does it.
        self.recovery.notify_one();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read that a write or an announcement overtook is not held: it would
    /// hide the newer state from every later read.
    #[test]
    fn a_read_from_before_a_change_is_not_cached() {
        let cache = ArrangementCache::default();
        let before = cache.generation();
        cache.set(Some(State::default()));
        cache.set_read(before, None);
        assert!(matches!(cache.get(), CachedArrangement::Loaded(_)));
        let before = cache.generation();
        cache.forget();
        cache.set_read(before, None);
        assert!(matches!(cache.get(), CachedArrangement::Cold));
        cache.set_read(cache.generation(), None);
        assert!(matches!(cache.get(), CachedArrangement::Legacy));
    }

    #[test]
    fn snapshot_versions_preserve_pending_intent_and_reject_unknown_versions() {
        let state = State {
            orders: BTreeMap::new(),
            pending: BTreeMap::from([(
                switchy_uuid::Uuid::from_u128(1),
                switchy_uuid::Uuid::from_u128(2),
            )]),
        };
        let snapshot = StatefulPluginSnapshot::new(ID, 2, serde_json::to_vec(&state).unwrap());
        assert_eq!(snapshot_state(&snapshot).unwrap().pending, state.pending);
        let legacy = StatefulPluginSnapshot::new(ID, 1, b"{}".to_vec());
        assert!(snapshot_state(&legacy).unwrap().pending.is_empty());
        assert!(snapshot_state(&StatefulPluginSnapshot::new(ID, 3, b"{}".to_vec())).is_err());
    }

    #[test]
    fn a_restore_adds_missing_tabs_after_those_here() {
        let [work, other, a, b, ended, later] =
            [1, 2, 3, 4, 5, 6].map(switchy_uuid::Uuid::from_u128);
        let mut state = State {
            orders: BTreeMap::from([(work, vec![b, later, a])]),
            pending: BTreeMap::from([(a, work)]),
        };
        state.add(State {
            orders: BTreeMap::from([(work, vec![a, ended, b]), (other, vec![ended])]),
            pending: BTreeMap::from([(a, other), (b, other), (ended, other)]),
        });
        assert_eq!(
            state,
            State {
                orders: BTreeMap::from([(work, vec![b, later, a, ended]), (other, vec![ended])]),
                pending: BTreeMap::from([(a, work), (ended, other)]),
            }
        );
    }

    /// A tab whose close was not saved before the server was killed is back where it was: its
    /// place is given up at once, but the tab only with the next save.
    #[test]
    fn a_restored_tab_returns_to_its_place() {
        let [work, a, b, c] = [1, 2, 3, 4].map(switchy_uuid::Uuid::from_u128);
        for gone in [vec![a], vec![b], vec![c], vec![a, b], vec![a, b, c]] {
            let mut here = vec![a, b, c];
            here.retain(|tab| !gone.contains(tab));
            let mut state = State {
                orders: BTreeMap::from([(work, here)]),
                pending: BTreeMap::new(),
            };
            state.add(State {
                orders: BTreeMap::from([(work, vec![a, b, c])]),
                pending: BTreeMap::new(),
            });
            assert_eq!(state.orders[&work], [a, b, c], "without {gone:?}");
        }
    }

    #[test]
    fn rejects_corrupt_and_duplicate_references() {
        assert!(decode(b"not-json").is_err());
        let id = switchy_uuid::Uuid::nil();
        let bytes = format!("{{\"{id}\":[\"{id}\",\"{id}\"]}}");
        assert!(decode(bytes.as_bytes()).is_err());
    }
    #[test]
    fn round_trip_preserves_absent_resource_references() {
        let orders = BTreeMap::from([(
            switchy_uuid::Uuid::nil(),
            vec![
                switchy_uuid::Uuid::from_u128(99),
                switchy_uuid::Uuid::from_u128(1),
            ],
        )]);
        assert_eq!(
            decode(&serde_json::to_vec(&orders).unwrap()).unwrap(),
            orders
        );
    }
}
