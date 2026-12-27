//! One snapshot participant: a contribution to this plugin's own
//! `bmux.snapshot.participant/v1` extension point, reached through the
//! activation's owned-extensions port in either packaging mode.
use bmux_plugin::owned_extensions::OwnedExtensions;
use bmux_snapshot_plugin_api::envelope::SectionV1;
use bmux_snapshot_plugin_api::extension_points::participant_v1 as point;
use bmux_snapshot_plugin_api::snapshot_participant_types_v1::ParticipantSnapshot;

/// Largest payload one participant may save.
const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// What the participant said, without how its answer travelled: a person reads
/// it (`bmux server status`, the notice after a restore).
fn participants_words(error: &str) -> &str {
    error
        .strip_prefix("service protocol error: plugin outcome ")
        .and_then(|outcome| outcome.split_once(": "))
        .map_or(error, |(_, words)| words)
}

/// `id`, contributed by `plugin_id` to this plugin's participant point.
#[derive(Clone)]
pub(crate) struct Participant {
    pub(crate) port: OwnedExtensions,
    pub(crate) plugin_id: String,
    pub(crate) id: String,
}

impl Participant {
    pub(crate) fn id(&self) -> String {
        self.id.clone()
    }

    fn call<R: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        request: &point::Request,
    ) -> impl std::future::Future<Output = Result<R, String>> + Send + 'static {
        let call = self.port.call::<point::Point, R>(&self.plugin_id, request);
        async move {
            call.await
                .map_err(|error| participants_words(&error.to_string()).to_owned())
        }
    }

    /// Participants that must be restored first.
    pub(crate) async fn dependencies(&self) -> Result<Vec<String>, String> {
        self.call(&point::Request::RestoreDependencies {
            participant_id: self.id.clone(),
        })
        .await
    }

    /// The participant's current state as a snapshot section.
    pub(crate) async fn snapshot(&self) -> Result<SectionV1, String> {
        let saved: ParticipantSnapshot = self
            .call(&point::Request::Snapshot {
                participant_id: self.id.clone(),
            })
            .await?;
        if saved.participant_id != self.id {
            return Err("participant returned a different snapshot identity".into());
        }
        if saved.payload.len() > MAX_PAYLOAD_BYTES {
            return Err("snapshot payload capacity exceeded".into());
        }
        Ok(SectionV1 {
            id: saved.participant_id,
            version: saved.schema_version,
            bytes: saved.payload,
        })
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
        self.call(&point::Request::Validate {
            snapshot: Self::wire(section),
        })
        .await
    }

    /// Replace the participant's state with a saved section.
    pub(crate) async fn restore(&self, section: SectionV1) -> Result<(), String> {
        self.call(&point::Request::Restore {
            snapshot: Self::wire(&section),
        })
        .await
    }

    /// Settle state before the final snapshot.
    pub(crate) async fn quiesce(&self) -> Result<(), String> {
        self.call(&point::Request::Quiesce {
            participant_id: self.id.clone(),
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::participants_words;

    #[test]
    fn an_error_is_what_the_participant_said() {
        assert_eq!(
            participants_words("service protocol error: plugin outcome 1: session 'a': no panes"),
            "session 'a': no panes"
        );
        assert_eq!(participants_words("not reached: gone"), "not reached: gone");
    }
}
