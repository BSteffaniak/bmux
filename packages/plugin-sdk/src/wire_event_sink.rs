//! `WireEventSink` — plugin-side boundary for publishing wire events.
//!
//! Wire events (`bmux_ipc::Event`) are the cross-process, protocol-stable
//! event stream that streaming/attach clients subscribe to. Historically
//! the server translated typed plugin events into wire events through
//! per-plugin bridges (`spawn_control_catalog_bridge`,
//! `spawn_client_events_bridge`, `spawn_performance_events_bridge`).
//!
//! This trait reverses that flow: plugins that need to publish on the
//! wire obtain a [`WireEventSinkHandle`] from the shared plugin state
//! registry and call [`WireEventSink::publish`] directly. The server
//! registers its concrete sink at startup. When the server is absent
//! (e.g. in unit tests), [`NoopWireEventSink`] swallows every publish.
//!
//! The trait is domain-agnostic: it carries an opaque
//! [`bmux_ipc::Event`], and it makes no assumption about which events
//! are valid or who publishes which kind. Capability gating and
//! per-plugin event ownership are expressed elsewhere (plugin
//! manifest + BPDL schemas).

use switchy_thread::sync::Arc;

use bmux_ipc::Event;

/// Sink for cross-process wire events published by plugins.
///
/// Implementations must be cheap to `clone` (the server stores one
/// `Arc<dyn WireEventSink>` behind a handle and shares it across every
/// plugin's activation path). `publish` is expected to be non-blocking
/// and failure-tolerant: events dropped by a saturated broadcast
/// channel are not re-delivered.
pub trait WireEventSink: Send + Sync {
    /// Publish `event` to every streaming/attach subscriber.
    ///
    /// Implementations should return `Ok(())` even when there are no
    /// receivers. Genuine errors (e.g. poisoned mutex, serialization
    /// failure on a downstream bridge) are surfaced via the `Result`
    /// so the caller can log and continue.
    ///
    /// # Errors
    ///
    /// Returns [`WireEventSinkError::PublishFailed`] when the sink
    /// encounters an internal failure (lock poison, queue saturation,
    /// transport error) that prevents delivering to all subscribers.
    fn publish(&self, event: Event) -> Result<(), WireEventSinkError>;

    /// Report whether a recipient currently has a live transport registration.
    ///
    /// Returns `None` when liveness inspection is unsupported or unavailable.
    /// This is a point-in-time observation, not a delivery guarantee.
    fn is_connected(&self, _recipient: switchy_uuid::Uuid) -> Option<bool> {
        None
    }

    /// Retain the latest opaque value for one live connection and kind.
    ///
    /// # Errors
    /// Returns an error when unsupported, disconnected, or retention limits
    /// are exceeded. Implementations must never fall back to broadcasting.
    fn publish_retained_to(
        &self,
        _recipient: switchy_uuid::Uuid,
        _kind: String,
        _payload: Vec<u8>,
    ) -> Result<(), WireEventSinkError> {
        Err(WireEventSinkError::PublishFailed(
            "recipient-scoped retained delivery is unsupported".into(),
        ))
    }

    /// Remove a recipient's retained value and any pending delivery.
    ///
    /// # Errors
    /// Returns an error when recipient-scoped retention is unsupported or
    /// the recipient is disconnected.
    fn clear_retained_to(
        &self,
        _recipient: switchy_uuid::Uuid,
        _kind: &str,
    ) -> Result<(), WireEventSinkError> {
        Err(WireEventSinkError::PublishFailed(
            "recipient-scoped retained delivery is unsupported".into(),
        ))
    }

    /// Register a pull source for `kind`. After [`Self::wake`] for a recipient, once the host can
    /// send to that recipient (it has room to queue a message), it calls the source and sends what
    /// it returns as a `PluginBusEvent` of this kind. Reading at send time instead of queueing
    /// keeps a slow recipient from accumulating messages: what it has not taken is read later,
    /// together.
    ///
    /// # Errors
    /// Returns an error when pull delivery is unsupported.
    fn register_pull_source(
        &self,
        _kind: String,
        _source: WirePullSource,
    ) -> Result<(), WireEventSinkError> {
        Err(WireEventSinkError::PublishFailed(
            "recipient-scoped pull delivery is unsupported".into(),
        ))
    }

    /// Ask the host to pull from the registered sources for `recipient` when it can send to them.
    ///
    /// # Errors
    /// Returns an error when pull delivery is unsupported or the recipient is disconnected.
    fn wake(&self, _recipient: switchy_uuid::Uuid) -> Result<(), WireEventSinkError> {
        Err(WireEventSinkError::PublishFailed(
            "recipient-scoped pull delivery is unsupported".into(),
        ))
    }

    /// Report whether the pull source of `kind` holds data back for `recipient`.
    ///
    /// The source has more to send, but sends no more until the recipient
    /// acknowledges what it was sent (it paces itself by the recipient). The
    /// host tells the transport carrying the recipient's
    /// connection while any source holds back, so a transport that measures
    /// its routes by demand sees it ([`bmux_ipc::transport::HoldBackReporter`]).
    /// A hint: a host that cannot pass it on ignores it.
    ///
    /// # Errors
    /// Returns an error when the recipient is disconnected.
    fn hold_back(
        &self,
        _recipient: switchy_uuid::Uuid,
        _kind: &str,
        _held: bool,
    ) -> Result<(), WireEventSinkError> {
        Ok(())
    }
}

/// A per-recipient source of wire payloads that the host pulls from when it can send to that
/// recipient: given the recipient, it returns the payload to send now, if any.
pub type WirePullSource = Arc<dyn Fn(switchy_uuid::Uuid) -> Option<Vec<u8>> + Send + Sync>;

/// Errors returned by [`WireEventSink::publish`].
#[derive(Debug, switchy_error_derive::Error)]
pub enum WireEventSinkError {
    /// The sink encountered an internal failure (lock poison, queue
    /// saturation, transport error). The event was not delivered to
    /// all subscribers.
    #[error("wire event sink failed to publish: {0}")]
    PublishFailed(String),
}

impl WireEventSinkError {
    const RECIPIENT_DISCONNECTED: &str = "recipient disconnected";

    /// The recipient of a delivery has no live connection.
    #[must_use]
    pub fn recipient_disconnected() -> Self {
        Self::PublishFailed(Self::RECIPIENT_DISCONNECTED.to_owned())
    }

    /// Whether the recipient has no live connection: usually it left while
    /// the event was made, which is no fault.
    #[must_use]
    pub fn is_recipient_disconnected(&self) -> bool {
        // A plugin in a library of its own gets the error as text, behind
        // what the host's error says before it.
        let Self::PublishFailed(reason) = self;
        reason.ends_with(Self::RECIPIENT_DISCONNECTED)
    }
}

/// No-op default impl. `publish` silently succeeds.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopWireEventSink;

impl WireEventSink for NoopWireEventSink {
    fn publish(&self, _event: Event) -> Result<(), WireEventSinkError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct CapturingSink {
        events: Mutex<Vec<Event>>,
    }

    impl WireEventSink for CapturingSink {
        fn publish(&self, event: Event) -> Result<(), WireEventSinkError> {
            self.events
                .lock()
                .map_err(|_| WireEventSinkError::PublishFailed("poisoned".into()))?
                .push(event);
            Ok(())
        }
    }

    #[test]
    fn a_disconnected_recipient_is_told_from_other_failures() {
        let error = WireEventSinkError::recipient_disconnected();
        assert!(error.is_recipient_disconnected());
        // As it comes back from the host of a plugin's library.
        let relayed = WireEventSinkError::PublishFailed(error.to_string());
        assert!(relayed.is_recipient_disconnected());
        let other = WireEventSinkError::PublishFailed("poisoned".into());
        assert!(!other.is_recipient_disconnected());
    }

    #[test]
    fn unsupported_retention_never_uses_public_publish() {
        let sink = CapturingSink {
            events: Mutex::new(Vec::new()),
        };
        let recipient = switchy_uuid::Uuid::nil();
        assert_eq!(sink.is_connected(recipient), None);
        assert_eq!(NoopWireEventSink.is_connected(recipient), None);
        assert!(
            sink.publish_retained_to(recipient, "private".into(), vec![1])
                .is_err()
        );
        assert!(sink.clear_retained_to(recipient, "private").is_err());
        assert!(sink.events.lock().unwrap().is_empty());
        assert!(
            NoopWireEventSink
                .publish_retained_to(recipient, "private".into(), vec![])
                .is_err()
        );
        assert!(
            NoopWireEventSink
                .clear_retained_to(recipient, "private")
                .is_err()
        );
    }

    #[test]
    fn noop_sink_accepts_any_event() {
        let sink = NoopWireEventSink;
        assert!(sink.publish(Event::ServerStarted).is_ok());
        assert!(sink.publish(Event::ServerStopping).is_ok());
    }
}
