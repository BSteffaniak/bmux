//! A plugin's own snapshot participants, served through the snapshot
//! plugin's participant extension point.
//!
//! A participant plugin keeps the `StatefulPlugin` handles it creates at
//! activation in an [`OwnParticipants`], contributes their ids to the
//! point, and answers the point's behavior calls with the methods here,
//! which run each synchronous participant call on the host's blocking pool.
//! Saved payloads cross as `(schema version, bytes)`.
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::{StatefulPluginHandle, StatefulPluginSnapshot};
// A participant set, locked only to install a handle or look one up.
// simulation-safe: uncontended, and never held across a switch
use std::sync::RwLock;

/// The participants one plugin serves, by id.
#[derive(Default)]
pub struct OwnParticipants(RwLock<Vec<StatefulPluginHandle>>);

impl core::fmt::Debug for OwnParticipants {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("OwnParticipants").finish_non_exhaustive()
    }
}

fn unavailable(id: &str) -> author::Error {
    author::Error::unavailable(format!("snapshot participant '{id}' is not active"))
}

impl OwnParticipants {
    /// An empty set.
    #[must_use]
    pub const fn new() -> Self {
        Self(RwLock::new(Vec::new()))
    }

    /// Serve `handle` under its id, replacing a handle with the same id (a
    /// re-activation).
    ///
    /// # Errors
    /// The set is poisoned.
    pub fn install(&self, handle: StatefulPluginHandle) -> author::Result<()> {
        let mut handles = self
            .0
            .write()
            .map_err(|_| author::Error::failed("snapshot participants poisoned"))?;
        let id = handle.as_dyn().id();
        handles.retain(|existing| existing.as_dyn().id() != id);
        handles.push(handle);
        Ok(())
    }

    fn find(&self, id: &str) -> author::Result<StatefulPluginHandle> {
        self.0
            .read()
            .map_err(|_| author::Error::failed("snapshot participants poisoned"))?
            .iter()
            .find(|handle| handle.as_dyn().id().as_str() == id)
            .cloned()
            .ok_or_else(|| unavailable(id))
    }

    async fn run<T: Send + 'static>(
        &self,
        id: &str,
        work: impl FnOnce(StatefulPluginHandle) -> author::Result<T> + Send + 'static,
    ) -> author::Result<T> {
        let handle = self.find(id)?;
        author::blocking("snapshot-participant", move || work(handle)).await?
    }

    /// Participants that must be restored before `id`.
    ///
    /// # Errors
    /// `id` is not served here.
    pub async fn restore_dependencies(&self, id: &str) -> author::Result<Vec<String>> {
        self.run(id, |handle| {
            Ok(handle
                .as_dyn()
                .restore_dependencies()
                .into_iter()
                .map(|dependency| dependency.as_str().to_owned())
                .collect())
        })
        .await
    }

    /// `id`'s current state: `(schema version, payload)`.
    ///
    /// # Errors
    /// `id` is not served here, or its capture failed.
    pub async fn snapshot(&self, id: &str) -> author::Result<(u32, Vec<u8>)> {
        let expected = id.to_owned();
        self.run(id, move |handle| {
            let saved = handle.as_dyn().snapshot().map_err(failed)?;
            if saved.id.as_str() != expected {
                return Err(author::Error::failed(
                    "participant returned a different snapshot identity",
                ));
            }
            Ok((saved.version, saved.bytes))
        })
        .await
    }

    /// Check a saved payload of `id` without applying it.
    ///
    /// # Errors
    /// `id` is not served here, or the payload is rejected.
    pub async fn validate(&self, id: &str, version: u32, bytes: Vec<u8>) -> author::Result<()> {
        self.run(id, move |handle| {
            let saved = StatefulPluginSnapshot::new(handle.as_dyn().id(), version, bytes);
            handle.as_dyn().validate_snapshot(&saved).map_err(failed)
        })
        .await
    }

    /// Replace `id`'s state with a saved payload.
    ///
    /// # Errors
    /// `id` is not served here, or the restore failed.
    pub async fn restore(&self, id: &str, version: u32, bytes: Vec<u8>) -> author::Result<()> {
        self.run(id, move |handle| {
            let saved = StatefulPluginSnapshot::new(handle.as_dyn().id(), version, bytes);
            handle.as_dyn().restore_snapshot(saved).map_err(failed)
        })
        .await
    }

    /// Settle `id` before the final snapshot.
    ///
    /// # Errors
    /// `id` is not served here, or it could not settle.
    pub async fn quiesce(&self, id: &str) -> author::Result<()> {
        self.run(id, |handle| {
            handle.as_dyn().prepare_final_snapshot().map_err(failed)
        })
        .await
    }
}

#[allow(clippy::needless_pass_by_value)] // Used as `map_err(failed)`, which passes the error by value.
fn failed(error: bmux_plugin_sdk::StatefulPluginError) -> author::Error {
    author::Error::failed(error.to_string())
}

/// Implement the snapshot plugin's participant point behavior
/// (`bmux_snapshot_plugin_api::extension_points::participant_v1::Behavior`)
/// for `$plugin` by serving the [`OwnParticipants`] in its field `$field`.
///
/// The calling crate depends on `bmux_snapshot_plugin_api` and declares
/// the contribution with `Declarations::extend`.
#[macro_export]
macro_rules! serve_own_participants {
    ($plugin:ty, $field:ident) => {
        impl ::bmux_snapshot_plugin_api::extension_points::participant_v1::Behavior for $plugin {
            async fn restore_dependencies(
                &self,
                _cx: &::bmux_plugin_sdk::author::Call,
                participant_id: ::std::string::String,
            ) -> ::bmux_plugin_sdk::author::Result<::std::vec::Vec<::std::string::String>> {
                self.$field.restore_dependencies(&participant_id).await
            }

            async fn snapshot(
                &self,
                _cx: &::bmux_plugin_sdk::author::Call,
                participant_id: ::std::string::String,
            ) -> ::bmux_plugin_sdk::author::Result<
                ::bmux_snapshot_plugin_api::snapshot_participant_types_v1::ParticipantSnapshot,
            > {
                let (schema_version, payload) = self.$field.snapshot(&participant_id).await?;
                Ok(
                    ::bmux_snapshot_plugin_api::snapshot_participant_types_v1::ParticipantSnapshot {
                        participant_id,
                        schema_version,
                        payload,
                    },
                )
            }

            async fn validate(
                &self,
                _cx: &::bmux_plugin_sdk::author::Call,
                snapshot: ::bmux_snapshot_plugin_api::snapshot_participant_types_v1::ParticipantSnapshot,
            ) -> ::bmux_plugin_sdk::author::Result<()> {
                self.$field
                    .validate(&snapshot.participant_id, snapshot.schema_version, snapshot.payload)
                    .await
            }

            async fn restore(
                &self,
                _cx: &::bmux_plugin_sdk::author::Call,
                snapshot: ::bmux_snapshot_plugin_api::snapshot_participant_types_v1::ParticipantSnapshot,
            ) -> ::bmux_plugin_sdk::author::Result<()> {
                self.$field
                    .restore(&snapshot.participant_id, snapshot.schema_version, snapshot.payload)
                    .await
            }

            async fn quiesce(
                &self,
                _cx: &::bmux_plugin_sdk::author::Call,
                participant_id: ::std::string::String,
            ) -> ::bmux_plugin_sdk::author::Result<()> {
                self.$field.quiesce(&participant_id).await
            }
        }
    };
}
