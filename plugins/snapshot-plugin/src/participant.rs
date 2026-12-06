//! One snapshot participant, wherever it lives.
//!
//! A participant is either a contribution to this plugin's own
//! `bmux.snapshot.participant/v1` extension point, reached through the
//! activation's owned-extensions port in either packaging mode, or a
//! handle in the in-process `StatefulPluginRegistry` (until every
//! participant has moved onto the point). Synchronous participant code runs
//! on the host's blocking pool.
use bmux_plugin::owned_extensions::OwnedExtensions;
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::{StatefulPluginHandle, StatefulPluginSnapshot};
use bmux_snapshot_plugin_api::envelope::SectionV1;
use bmux_snapshot_plugin_api::extension_points::participant_v1 as point;
use bmux_snapshot_plugin_api::snapshot_participant_types_v1::ParticipantSnapshot;

/// Largest payload one participant may save.
const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub(crate) enum Participant {
    /// An in-process registry handle.
    Local(StatefulPluginHandle),
    /// `id`, contributed by `plugin_id` to this plugin's participant point.
    Contributed {
        port: OwnedExtensions,
        plugin_id: String,
        id: String,
    },
}

async fn on_pool<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    author::blocking(name, work)
        .await
        .map_err(|error| error.message)
}

impl Participant {
    pub(crate) fn id(&self) -> String {
        match self {
            Self::Local(handle) => handle.as_dyn().id().as_str().to_owned(),
            Self::Contributed { id, .. } => id.clone(),
        }
    }

    fn call<R: serde::de::DeserializeOwned + Send + 'static>(
        port: &OwnedExtensions,
        plugin_id: &str,
        request: &point::Request,
    ) -> impl std::future::Future<Output = Result<R, String>> + Send + 'static {
        let call = port.call::<point::Point, R>(plugin_id, request);
        async move { call.await.map_err(|error| error.to_string()) }
    }

    /// Participants that must be restored first.
    pub(crate) async fn dependencies(&self) -> Result<Vec<String>, String> {
        match self {
            Self::Local(handle) => {
                let handle = handle.clone();
                on_pool("snapshot-participant-dependencies", move || {
                    handle
                        .as_dyn()
                        .restore_dependencies()
                        .into_iter()
                        .map(|dependency| dependency.as_str().to_owned())
                        .collect()
                })
                .await
            }
            Self::Contributed {
                port,
                plugin_id,
                id,
            } => {
                Self::call(
                    port,
                    plugin_id,
                    &point::Request::RestoreDependencies {
                        participant_id: id.clone(),
                    },
                )
                .await
            }
        }
    }

    /// The participant's current state as a snapshot section.
    pub(crate) async fn snapshot(&self) -> Result<SectionV1, String> {
        let section = match self {
            Self::Local(handle) => {
                let handle = handle.clone();
                let saved = on_pool("snapshot-participant-snapshot", move || {
                    handle
                        .as_dyn()
                        .snapshot()
                        .map_err(|error| error.to_string())
                })
                .await??;
                SectionV1 {
                    id: saved.id.as_str().to_owned(),
                    version: saved.version,
                    bytes: saved.bytes,
                }
            }
            Self::Contributed {
                port,
                plugin_id,
                id,
            } => {
                let saved: ParticipantSnapshot = Self::call(
                    port,
                    plugin_id,
                    &point::Request::Snapshot {
                        participant_id: id.clone(),
                    },
                )
                .await?;
                if saved.participant_id != *id {
                    return Err("participant returned a different snapshot identity".into());
                }
                SectionV1 {
                    id: saved.participant_id,
                    version: saved.schema_version,
                    bytes: saved.payload,
                }
            }
        };
        if section.bytes.len() > MAX_PAYLOAD_BYTES {
            return Err("snapshot payload capacity exceeded".into());
        }
        Ok(section)
    }

    fn wire(section: &SectionV1) -> ParticipantSnapshot {
        ParticipantSnapshot {
            participant_id: section.id.clone(),
            schema_version: section.version,
            payload: section.bytes.clone(),
        }
    }

    /// Check a saved section without applying it.
    pub(crate) async fn validate(&self, section: &SectionV1) -> Result<(), String> {
        match self {
            Self::Local(handle) => {
                let handle = handle.clone();
                let (version, bytes) = (section.version, section.bytes.clone());
                on_pool("snapshot-participant-validate", move || {
                    let saved = StatefulPluginSnapshot::new(handle.as_dyn().id(), version, bytes);
                    handle
                        .as_dyn()
                        .validate_snapshot(&saved)
                        .map_err(|error| error.to_string())
                })
                .await?
            }
            Self::Contributed {
                port, plugin_id, ..
            } => {
                Self::call(
                    port,
                    plugin_id,
                    &point::Request::Validate {
                        snapshot: Self::wire(section),
                    },
                )
                .await
            }
        }
    }

    /// Replace the participant's state with a saved section.
    pub(crate) async fn restore(&self, section: SectionV1) -> Result<(), String> {
        match self {
            Self::Local(handle) => {
                let handle = handle.clone();
                on_pool("snapshot-participant-restore", move || {
                    let saved = StatefulPluginSnapshot::new(
                        handle.as_dyn().id(),
                        section.version,
                        section.bytes,
                    );
                    handle
                        .as_dyn()
                        .restore_snapshot(saved)
                        .map_err(|error| error.to_string())
                })
                .await?
            }
            Self::Contributed {
                port, plugin_id, ..
            } => {
                Self::call(
                    port,
                    plugin_id,
                    &point::Request::Restore {
                        snapshot: Self::wire(&section),
                    },
                )
                .await
            }
        }
    }

    /// Settle state before the final snapshot.
    pub(crate) async fn quiesce(&self) -> Result<(), String> {
        match self {
            Self::Local(handle) => {
                let handle = handle.clone();
                on_pool("snapshot-participant-quiesce", move || {
                    handle
                        .as_dyn()
                        .prepare_final_snapshot()
                        .map_err(|error| error.to_string())
                })
                .await?
            }
            Self::Contributed {
                port,
                plugin_id,
                id,
            } => {
                Self::call(
                    port,
                    plugin_id,
                    &point::Request::Quiesce {
                        participant_id: id.clone(),
                    },
                )
                .await
            }
        }
    }
}
