//! Versioned snapshot contract for the tabs plugin's durable arrangement data.
//! Capture the owner storage, not a live-context projection: temporarily absent
//! resources must survive export and partial restore.
use super::{TAB_ORDER_MUTATION, parse_stored_tab_order_value};
use bmux_plugin::{HostRuntimeApi, PluginStateRegistry};
use bmux_plugin_sdk::{
    PluginEventKind, PluginHostServices, StatefulPlugin, StatefulPluginError, StatefulPluginHandle,
    StatefulPluginResult, StatefulPluginSnapshot, StorageGetRequest, StorageSetRequest,
};
use bmux_snapshot_runtime::StatefulPluginRegistry;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub orders: BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>>,
    pub pending: BTreeMap<switchy_uuid::Uuid, switchy_uuid::Uuid>,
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

pub fn write_state(caller: &impl HostRuntimeApi, state: &State) -> Result<(), String> {
    caller
        .storage_set(&StorageSetRequest::new(
            state_key(),
            serde_json::to_vec(state).map_err(|error| error.to_string())?,
        ))
        .map_err(|error| error.to_string())
}

const ID: PluginEventKind = PluginEventKind::from_static("bmux.tabs/arrangements");
fn key() -> bmux_plugin_sdk::StorageKey {
    bmux_plugin_sdk::storage_key!("tabs.arrangements.v1")
}

pub fn read(
    caller: &impl HostRuntimeApi,
) -> Result<Option<BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>>>, String> {
    read_state(caller).map(|state| state.map(|state| state.orders))
}

fn decode(bytes: &[u8]) -> Result<BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>>, String> {
    let orders: BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>> =
        serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid tab arrangements: {error}"))?;
    for order in orders.values() {
        let mut ids = std::collections::HashSet::new();
        if order.iter().any(|id| !ids.insert(*id)) {
            return Err("duplicate tab reference in arrangement".into());
        }
    }
    Ok(orders)
}

pub fn write(
    states: &PluginStateRegistry,
    caller: &impl HostRuntimeApi,
    orders: &BTreeMap<switchy_uuid::Uuid, Vec<switchy_uuid::Uuid>>,
) -> Result<(), String> {
    let mut state = read_state(caller)?.unwrap_or_default();
    state.orders = orders.clone();
    write_state(caller, &state)?;
    if let Some(flag) = states.get::<bmux_snapshot_runtime::SnapshotDirtyFlagHandle>() {
        flag.read()
            .map_err(|_| "snapshot dirty flag lock poisoned")?
            .0
            .mark_dirty();
    }
    Ok(())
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
    registry: &PluginStateRegistry,
    recovery: Arc<switchy_async::sync::Notify>,
) -> Result<(), String> {
    {
        let _guard = TAB_ORDER_MUTATION.lock_blocking()?;
        if read(&caller)?.is_none() {
            let root = std::path::Path::new(data_dir).join("plugin-storage/bmux.tabs");
            let mut orders = BTreeMap::new();
            let mut legacy = None;
            if root.try_exists().map_err(|error| error.to_string())? {
                for entry in std::fs::read_dir(root).map_err(|error| error.to_string())? {
                    let entry = entry.map_err(|error| error.to_string())?;
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else { continue };
                    if name == "tabs.order.bin" {
                        legacy = Some(parse_stored_tab_order_value(
                            std::fs::read(entry.path()).map_err(|error| error.to_string())?,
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
                                std::fs::read(entry.path()).map_err(|error| error.to_string())?,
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
            write(registry, &caller, &orders)?;
        }
    }
    let stateful = bmux_snapshot_runtime::get_or_init_stateful_registry(
        || registry.get::<StatefulPluginRegistry>(),
        |fresh| {
            registry.register_communal::<StatefulPluginRegistry>(fresh);
        },
    );
    stateful
        .write()
        .map_err(|_| "stateful registry lock poisoned")?
        .push(StatefulPluginHandle::new(Arrangements { caller, recovery }));
    Ok(())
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

struct Arrangements {
    caller: PluginHostServices,
    /// Wakes the catalog observer, which completes pending placements and
    /// republishes the tab list.
    recovery: Arc<switchy_async::sync::Notify>,
}

impl StatefulPlugin for Arrangements {
    fn id(&self) -> PluginEventKind {
        ID
    }
    fn restore_dependencies(&self) -> Vec<PluginEventKind> {
        vec![PluginEventKind::from_static("bmux.contexts/context-state")]
    }

    fn snapshot(&self) -> StatefulPluginResult<StatefulPluginSnapshot> {
        let _guard = TAB_ORDER_MUTATION.lock_blocking().map_err(|details| {
            StatefulPluginError::SnapshotFailed {
                plugin: ID.as_str().into(),
                details,
            }
        })?;
        let orders = read_state(&self.caller)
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
        let restore = || -> Result<(), String> {
            let _guard = TAB_ORDER_MUTATION.lock_blocking()?;
            write_state(&self.caller, &snapshot_state(&snapshot)?)
        };
        restore().map_err(|details| StatefulPluginError::RestoreFailed {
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
