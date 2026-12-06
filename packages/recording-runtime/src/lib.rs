//! Neutral primitive crate for the recording-plugin domain.
//!
//! Hosts the `RecordingSink` trait, a handle newtype for registry
//! lookup, `RecordMeta` (per-event metadata), and a `DefaultNoOp`
//! fallback impl. `RecordingRuntime` concrete + file I/O live in the
//! plugin impl crate.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

use bmux_recording_protocol::{RecordingEventKind, RecordingPayload as ProtocolRecordingPayload};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use switchy_uuid::Uuid;

type RecordingPayload = ProtocolRecordingPayload<bmux_ipc::Event, bmux_ipc::ErrorCode>;

/// Per-event metadata attached to each record written through the
/// sink. Lives here (not in `bmux_ipc`) because it is shared between
/// server's write path and the recording plugin's runtime; neither
/// side needs to wire-serialize it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordMeta {
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub pane_id: Option<Uuid>,
    #[serde(default)]
    pub client_id: Option<Uuid>,
}

/// Fast-path recording write contract, implemented by the recording
/// plugin and stored in the plugin state registry so server can look
/// it up and write to it without depending on the plugin impl crate.
///
/// The trait is intentionally narrow — a single `record` method — so
/// the implementation can mutex-guard internal runtimes without
/// forcing the contract to leak runtime handles.
pub trait RecordingSink: Send + Sync {
    /// Write a single record into whatever runtimes are active. The
    /// call is expected to be cheap (lock a mutex, append to a
    /// channel) and must not block on disk I/O.
    fn record(&self, kind: RecordingEventKind, payload: RecordingPayload, meta: RecordMeta);

    /// Whether a record of `kind` with `meta` would be kept now. Hot paths ask before building
    /// a payload (copying pane output, say) that would be dropped. Sinks that cannot tell
    /// answer `true`.
    fn accepts(&self, _kind: RecordingEventKind, _meta: RecordMeta) -> bool {
        true
    }

    /// Enqueue with explicit failure reporting, without a durability claim.
    ///
    /// # Errors
    /// Unsupported sinks reject rather than silently acknowledge lost events.
    fn record_checked(
        &self,
        _kind: RecordingEventKind,
        _payload: RecordingPayload,
        _meta: RecordMeta,
    ) -> Result<(), String> {
        Err("recording sink does not support checked enqueue".into())
    }
}

/// Registry newtype wrapping an `Arc<dyn RecordingSink>`. Server reads
/// this on every pane-output event and calls `.record()`.
#[derive(Clone)]
pub struct RecordingSinkHandle(pub Arc<dyn RecordingSink>);

impl RecordingSinkHandle {
    #[must_use]
    pub fn new<S: RecordingSink + 'static>(sink: S) -> Self {
        Self(Arc::new(sink))
    }

    #[must_use]
    pub fn from_arc(sink: Arc<dyn RecordingSink>) -> Self {
        Self(sink)
    }

    #[must_use]
    pub fn noop() -> Self {
        Self::new(NoopRecordingSink)
    }
}

/// No-op default impl. Registered by server at startup; the recording
/// plugin overwrites during `activate`.
#[derive(Debug, Default)]
pub struct NoopRecordingSink;

impl RecordingSink for NoopRecordingSink {
    fn record(&self, _kind: RecordingEventKind, _payload: RecordingPayload, _meta: RecordMeta) {}
}

/// Default rolling-recording configuration (window seconds + enabled
/// event kinds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollingRecordingSettings {
    pub window_secs: u64,
    pub event_kinds: Vec<RecordingEventKind>,
}

impl RollingRecordingSettings {
    #[must_use]
    pub const fn is_available(&self) -> bool {
        self.window_secs > 0 && !self.event_kinds.is_empty()
    }

    #[must_use]
    pub fn capture_input(&self) -> bool {
        self.event_kinds.contains(&RecordingEventKind::PaneInputRaw)
    }
}
