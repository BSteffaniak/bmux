//! Neutral primitive crate for pane-runtime state.
//!
//! Hosts the pure-data types that describe pane runtime (layout tree,
//! pane identity records, floating surfaces, resurrection metadata)
//! plus the trait abstractions + handle newtypes that let core code
//! (`packages/server`) consume pane runtime owned by the
//! `bmux.pane_runtime` plugin without depending on the plugin impl
//! crate or on `bmux_pty`/tokio terminal runtime internals.
//!
//! ## Layout
//!
//! - `layout`: layout tree types (`PaneLayoutNode`, split direction,
//!   rect, floating surface).
//! - `floating`: a floating pane's geometry, creation and changes.
//! - `meta`: per-pane identity + launch + resurrection records.
//! - `attach`: `AttachViewport` record shared between server's attach
//!   path and the plugin's layout math.
//! - `output`: the `OutputRead` record.
//! - `error`: `SessionRuntimeError`.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

pub mod attach;
pub mod error;
pub mod floating;
pub mod layout;
pub mod manager_handle;
pub mod meta;
pub mod output;

pub use attach::{AttachContentRegion, AttachViewport};
pub use error::SessionRuntimeError;
pub use floating::{
    FloatingAxis, FloatingGeometry, FloatingLength, FloatingPaneChange, FloatingPaneRequest,
    FloatingPanesToggled, FloatingPlacement,
};
pub use layout::{
    FloatingPaneLayer, FloatingPaneScope, FloatingSurfaceRuntime, LayoutRect, NamedPaneLayout,
    PaneLayoutNode, PaneResizeDirection, contains_pane,
};
pub use manager_handle::{
    AttachGridSnapshotState, AttachGridWindowState, AttachLayoutState, AttachPaneFrame,
    AttachPaneGridSnapshot, AttachPaneGridWindow, AttachPaneGridWindowRequest,
    AttachPaneScrollbackPin, AttachPaneScrollbackUnpinAck, AttachPaneSnapshotState,
    AttachSnapshotState, CaptureSlice, CaptureSlices, CaptureSlicesRequest,
    FloatingPaneRuntimeSummary, ForegroundJob, ForegroundObservation, HistoryEnd,
    HistoryFetchError, HistorySearchRequest, HistorySearchStep, NoopSessionRuntimeManager,
    OutputReader, PaneAgentReport, PaneClipboardWrite, PaneProcessIdentity, PaneProcessSignal,
    PaneScreenText, PaneScrollbackMetadata, PaneSignals, RemovedRuntimeInfo, RestoreRuntimeRequest,
    RuntimeFuture, RuntimeStartPending, SessionRuntimeManagerApi, SessionRuntimeManagerHandle,
    SessionRuntimeSnapshot,
};
pub use meta::{PaneCommandSource, PaneLaunchSpec, PaneResurrectionSnapshot, PaneRuntimeMeta};
pub use output::OutputRead;
