//! `SessionRuntimeManagerApi` trait + handle newtype.
//!
//! The pane-runtime plugin's `SessionRuntimeManager` implements this
//! trait; the plugin's handlers dispatch through it instead of holding a
//! concrete `Mutex<SessionRuntimeManager>`.

#![allow(clippy::too_many_arguments)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]

use crate::{
    AttachViewport, FloatingPaneChange, FloatingPaneLayer, FloatingPaneRequest, FloatingPaneScope,
    FloatingPanesToggled, FloatingSurfaceRuntime, LayoutRect, PaneLayoutNode, PaneResizeDirection,
    PaneRuntimeMeta, SessionRuntimeError,
};
use bmux_attach_layout_protocol::{
    AttachPaneChunk, AttachPaneInputMode, AttachPaneMouseProtocol, AttachScene, PaneFocusDirection,
    PaneLaunchCommand, PaneLayoutNode as IpcPaneLayoutNode, PaneSelector, PaneSplitDirection,
    PaneState, PaneSummary,
};
use bmux_session_models::{ClientId, SessionId};
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use switchy_uuid::Uuid;

/// Opaque projection of a removed session runtime — carries the info
/// server needs after `remove_runtime` without leaking the concrete
/// pane-runtime types.
#[derive(Debug, Clone, Default)]
pub struct RemovedRuntimeInfo {
    pub session_id: SessionId,
    pub attached_clients: BTreeSet<ClientId>,
    /// Opaque payload the plugin uses to actually shut down the
    /// removed runtime asynchronously. Kept behind an `Any` so server
    /// can round-trip it back through `shutdown_runtime_handle`
    /// without interpreting it.
    // simulation-safe: taken once, uncontended, by the removed runtime's single owner
    pub shutdown_token: Arc<std::sync::Mutex<Option<Box<dyn std::any::Any + Send + 'static>>>>,
}

/// Attach-layout DTO returned by `attach_layout_state`.
#[derive(Debug, Clone)]
pub struct AttachLayoutState {
    pub focused_pane_id: Uuid,
    pub panes: Vec<PaneSummary>,
    pub layout_root: IpcPaneLayoutNode,
    pub scene: AttachScene,
    pub zoomed: bool,
}

/// Attach-snapshot DTO returned by `attach_snapshot_state`.
#[derive(Debug, Clone)]
pub struct AttachSnapshotState {
    pub focused_pane_id: Uuid,
    pub panes: Vec<PaneSummary>,
    pub layout_root: IpcPaneLayoutNode,
    pub scene: AttachScene,
    pub zoomed: bool,
    pub chunks: Vec<AttachPaneChunk>,
    pub pane_mouse_protocols: Vec<AttachPaneMouseProtocol>,
    pub pane_input_modes: Vec<AttachPaneInputMode>,
}

/// Attach-pane-snapshot DTO.
#[derive(Debug, Clone)]
pub struct AttachPaneSnapshotState {
    pub chunks: Vec<AttachPaneChunk>,
    pub pane_mouse_protocols: Vec<AttachPaneMouseProtocol>,
    pub pane_input_modes: Vec<AttachPaneInputMode>,
}

/// Structured terminal-grid snapshot for one pane.
#[derive(Debug, Clone)]
pub struct AttachPaneGridSnapshot {
    pub pane_id: Uuid,
    pub stream_end: u64,
    pub encoded: Vec<u8>,
}

/// Structured terminal-grid snapshot DTO.
#[derive(Debug, Clone)]
pub struct AttachGridSnapshotState {
    pub snapshots: Vec<AttachPaneGridSnapshot>,
}

/// Bounded structured terminal-grid scrollback window request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachPaneGridWindowRequest {
    pub pane_id: Uuid,
    pub scrollback_offset: usize,
    pub rows: usize,
    pub anchor_total_scrolled_rows: Option<u64>,
    pub pin_id: Option<u64>,
}

/// Immutable per-client pane-history capture used by frozen scrollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachPaneScrollbackPin {
    pub width: u16,
    pub height: u16,
    pub history_truncated: bool,
    pub history_line_count: usize,
    pub capture_id: Uuid,
    pub pane_id: Uuid,
    pub pin_id: u64,
    pub total_scrolled_rows: u64,
    pub max_scrollback_offset: usize,
    pub stream_end: u64,
}

/// Logical slice termination within an immutable capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryEnd {
    Continue,
    HardBreak,
    Open,
}

/// A bulk read of one immutable pin: slices from `position` on, as the
/// single-slice reads would return them with the same `limits`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureSlicesRequest {
    /// Main-screen physical rows rather than logical history lines.
    pub main_rows: bool,
    /// Line (or row) and cell offset of the first slice.
    pub position: (usize, usize),
    /// Read whole lines before `position`'s line rather than after it.
    pub descending: bool,
    pub max_lines: usize,
    /// Per-slice columns and text bytes, as the single-slice reads take them.
    pub limits: (usize, usize),
    pub max_reply_bytes: usize,
}

/// One slice of a bulk read; its cells index the read's style table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSlice {
    pub line_index: usize,
    pub cell_offset: usize,
    pub encoded: Vec<u8>,
    pub next_cell_offset: usize,
    pub end: HistoryEnd,
}

/// Slices of a bulk read and the JSON style table their cells index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSlices {
    pub styles: Vec<u8>,
    pub slices: Vec<CaptureSlice>,
}

/// One step of a text search in a pane's history, from the newest line to the oldest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySearchRequest {
    /// The caller's capture to search (its pin and identity) instead of the live history. Its
    /// lines are counted from its first, live ones from the first there ever was.
    pub pin: Option<(u64, Uuid)>,
    pub text: String,
    pub ignore_case: bool,
    /// Where the step before left off.
    pub before: Option<bmux_terminal_grid::SearchPlace>,
}

/// What a step found, and in what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySearchStep {
    pub step: bmux_terminal_grid::SearchStep,
    /// The pane's terminal, which is a new one when the pane is restarted, or the capture.
    pub history_id: Uuid,
    pub width: usize,
    pub screen_rows: usize,
    pub total_scrolled_rows: u64,
    /// The oldest line the live history holds.
    pub oldest_line: u64,
    /// The first line of it that can still change.
    pub settled_line: u64,
    /// The program is on the alternate screen; the history is the main screen's.
    pub alternate_screen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryFetchError {
    StaleCapture,
    Unavailable,
    InvalidOffset,
    BudgetExhausted,
    Runtime(SessionRuntimeError),
}

impl From<SessionRuntimeError> for HistoryFetchError {
    fn from(error: SessionRuntimeError) -> Self {
        match error {
            SessionRuntimeError::ResponseBudgetExceeded => Self::BudgetExhausted,
            other => Self::Runtime(other),
        }
    }
}

/// Result of releasing one frozen-scrollback pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachPaneScrollbackUnpinAck {
    pub pane_id: Uuid,
    pub pin_id: u64,
    pub released: bool,
}

/// Pane metadata used to resolve client scrollback-mode rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneScrollbackMetadata {
    pub pane_id: Uuid,
    pub name: Option<String>,
    pub shell: String,
    pub active_command: Option<String>,
    /// The directory shell integration last reported.
    pub last_known_cwd: Option<String>,
}

/// Bounded structured terminal-grid scrollback window for one pane.
#[derive(Debug, Clone)]
pub struct AttachPaneGridWindow {
    pub pane_id: Uuid,
    pub scrollback_offset: usize,
    pub max_scrollback_offset: usize,
    pub total_scrolled_rows: u64,
    pub anchor_delta_rows: usize,
    pub anchor_clamped: bool,
    pub stream_end: u64,
    pub encoded: Vec<u8>,
}

/// Structured terminal-grid scrollback window DTO.
#[derive(Debug, Clone)]
pub struct AttachGridWindowState {
    pub windows: Vec<AttachPaneGridWindow>,
}

/// How a client takes a pane's output. Each way is told of new output once until it takes it:
/// clients reading on request by an `OutputAvailable` event, clients it is pushed to by a wake.
/// A push taking output does not re-arm the event, so a pane flooding output to pushed clients
/// does not also flood every client with events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputReader {
    /// A client's own request (a read, a snapshot).
    Request,
    /// A push to a subscribed client.
    Push,
}

/// A frame bringing a client's replica of one pane's grid level with it.
#[derive(Debug, Clone)]
pub struct AttachPaneFrame {
    pub pane_id: Uuid,
    /// The program is inside a synchronized update (DEC mode 2026) as of this frame: a client
    /// holds rendering until it ends or times out.
    pub sync_update_active: bool,
    /// How many synchronized updates the program has finished as of this frame: a change while
    /// one is open means the next frame began since the client's last one.
    pub sync_updates_ended: u64,
    /// The frame, as `bmux_terminal_grid::TerminalGrid::write_frame_since` writes it.
    pub encoded: Vec<u8>,
    /// `bmux-bench replay` markers the program wrote since the client's last frame, as written
    /// (empty unless the server logs replay).
    pub replay_markers: Vec<u8>,
    /// Clipboard writes (OSC 52) the program made since the client's last frame, for the
    /// client's clipboard policy.
    pub clipboard_writes: Vec<PaneClipboardWrite>,
}

/// A clipboard write a pane's program made (OSC 52).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneClipboardWrite {
    /// The selection it names (`c` clipboard, `p` primary, ...), as given.
    pub selection: String,
    pub text: String,
}

/// Process identity for a running pane runtime. `pid` is the spawned
/// shell/process id; `process_group_id` is the platform process-group
/// root when available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneProcessIdentity {
    pub session_id: SessionId,
    pub pane_id: Uuid,
    pub pid: Option<u32>,
    pub process_group_id: Option<i32>,
}

/// What runs in the foreground of a pane's terminal when that is not the
/// pane's own shell: each process of the terminal's foreground process group
/// by its command line, the group leader first. A pane whose foreground
/// cannot be observed now is listed as [`ForegroundObservation::Unknown`],
/// with no group or commands: its job may or may not still run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundJob {
    pub session_id: SessionId,
    pub pane_id: Uuid,
    pub process_group_id: i32,
    pub commands: Vec<String>,
    pub observation: ForegroundObservation,
}

/// Whether a pane's foreground job was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundObservation {
    Known,
    Unknown,
}

/// What a pane's program last signalled beyond its screen, kept as state so
/// readers see current values rather than depending on catching every event.
/// `revision` changes whenever any of them does; `screen_revision` whenever
/// the screen's content does (not for cursor moves or redraws that change
/// nothing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneSignals {
    pub session_id: SessionId,
    pub pane_id: Uuid,
    pub revision: u64,
    /// The last title (OSC 0/2).
    pub title: Option<String>,
    /// The last working directory reported with OSC 7, as sent.
    pub working_directory: Option<String>,
    /// The last OSC 9;4 progress, from the `4`.
    pub progress: Option<String>,
    /// The last finished command's exit status (OSC 133 D); cleared when a
    /// command starts (OSC 133 C).
    pub exit_status: Option<u32>,
    /// How many notifications (OSC 9/777) it has sent, and the last one.
    pub notifications: u64,
    pub last_notification: Option<String>,
    /// How many times it rang the bell.
    pub bells: u64,
    /// The last state a program in the pane reported for itself (an agent
    /// through its hooks), and how many reports there were.
    pub report: Option<PaneAgentReport>,
    pub reports: u64,
    pub screen_revision: u64,
    /// Changes whenever the pane's foreground job does (see
    /// [`ForegroundJob`]).
    pub foreground_revision: u64,
}

/// A program's report of its own state: `state` as sent (`working`,
/// `blocked`, `idle` or `release`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneAgentReport {
    pub state: String,
    pub agent: Option<String>,
    pub message: Option<String>,
}

/// The rows a pane shows, as text with trailing blanks trimmed. `revision`
/// changes whenever the screen may have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneScreenText {
    pub revision: u64,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneProcessSignal {
    Interrupt,
    Terminate,
    Kill,
    Hangup,
}

/// Public projection of a floating pane runtime.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FloatingPaneRuntimeSummary {
    pub id: Uuid,
    pub pane_id: Uuid,
    pub anchor_pane_id: Option<Uuid>,
    pub context_id: Option<Uuid>,
    pub client_id: Option<ClientId>,
    pub rect: LayoutRect,
    pub scope: FloatingPaneScope,
    pub layer: FloatingPaneLayer,
    pub z: i32,
    pub visible: bool,
    pub opaque: bool,
    pub accepts_input: bool,
    pub cursor_owner: bool,
}

/// Per-session pane-runtime projection used when building a
/// persistence snapshot.
#[derive(Debug, Clone)]
pub struct SessionRuntimeSnapshot {
    pub session_id: SessionId,
    pub panes: Vec<PaneRuntimeMeta>,
    /// Those of `panes` whose programs cannot be resumed from a snapshot
    /// (their process authority dies with the server), read together with
    /// `panes`, so a snapshot never records one of them as resumable.
    pub nonresumable_pane_ids: BTreeSet<Uuid>,
    pub focused_pane_id: Uuid,
    /// Pane currently zoomed to fill the scene root, if any. `None`
    /// means the session renders its normal tiled layout.
    pub zoomed_pane_id: Option<Uuid>,
    pub layout_root: Option<PaneLayoutNode>,
    pub floating_surfaces: Vec<FloatingSurfaceRuntime>,
    pub attached_clients: BTreeSet<ClientId>,
    pub attach_viewport: Option<AttachViewport>,
}

/// Restore inputs for [`SessionRuntimeManagerApi::restore_runtime`].
///
/// Grouped into a struct so restoring additional view state (zoom,
/// viewport) doesn't grow an already-wide positional signature.
#[derive(Debug, Clone, Default)]
pub struct RestoreRuntimeRequest {
    /// Layout tree to restore. `None` derives a layout from `panes`.
    pub layout_root: Option<PaneLayoutNode>,
    /// Pane that should hold focus after restore.
    pub focused_pane_id: Uuid,
    /// Pane that should be zoomed after restore. Implementations may
    /// drop the zoom when it doesn't satisfy their zoom invariants.
    pub zoomed_pane_id: Option<Uuid>,
    /// Floating surfaces anchored in this session.
    pub floating_surfaces: Vec<FloatingSurfaceRuntime>,
    /// Last known attach viewport, used to size restored PTYs.
    pub attach_viewport: Option<AttachViewport>,
}

impl RestoreRuntimeRequest {
    /// Minimal request restoring only focus, letting the layout be
    /// derived from the pane list.
    #[must_use]
    pub fn with_focus(focused_pane_id: Uuid) -> Self {
        Self {
            focused_pane_id,
            ..Self::default()
        }
    }

    /// Set the layout tree, builder-style.
    #[must_use]
    pub fn layout_root(mut self, layout_root: Option<PaneLayoutNode>) -> Self {
        self.layout_root = layout_root;
        self
    }
}

/// A runtime start still running when its caller's budget ran out
/// ([`SessionRuntimeManagerApi::start_runtime_within`]). It will publish the
/// runtime when it is ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeStartPending {
    pub session_id: SessionId,
}

impl std::fmt::Display for RuntimeStartPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "session {} runtime still starting when the caller's deadline passed",
            self.session_id.0
        )
    }
}

impl std::error::Error for RuntimeStartPending {}

/// A runtime operation that waits for panes to start or stop.
pub type RuntimeFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Trait implemented by the pane-runtime plugin's
/// `SessionRuntimeManager`. Server + other plugins consume pane
/// runtime exclusively through this trait object.
pub trait SessionRuntimeManagerApi: Send + Sync {
    // ── Session lifecycle ──────────────────────────────────────────

    /// Start `session_id`'s runtime, waiting at most `budget` (`None`: until
    /// it ends) for it to be ready. A start that outlasts the budget keeps
    /// going, a later start of the session joins it, and this returns
    /// [`RuntimeStartPending`].
    fn start_runtime_within(
        &self,
        session_id: SessionId,
        budget: Option<std::time::Duration>,
    ) -> RuntimeFuture<'_, bmux_error::Result<()>>;

    fn restore_runtime(
        &self,
        session_id: SessionId,
        panes: &[PaneRuntimeMeta],
        request: RestoreRuntimeRequest,
    ) -> bmux_error::Result<()>;

    fn remove_runtime(&self, session_id: SessionId) -> Option<RemovedRuntimeInfo>;
    fn remove_all_runtimes(&self) -> Vec<RemovedRuntimeInfo>;
    fn session_exists(&self, session_id: SessionId) -> bool;
    fn active_session_ids(&self) -> Vec<SessionId>;

    // ── Pane lifecycle ─────────────────────────────────────────────

    /// Split a pane with a fresh shell, answering once the shell started.
    /// The target keeps `ratio_percent` (10..=90, clamped) of its place.
    fn split_pane(
        &self,
        session_id: SessionId,
        target: Option<PaneSelector>,
        direction: PaneSplitDirection,
        ratio_percent: u8,
    ) -> RuntimeFuture<'_, bmux_error::Result<Uuid>>;

    fn launch_pane(
        &self,
        session_id: SessionId,
        target: Option<PaneSelector>,
        direction: PaneSplitDirection,
        name: Option<String>,
        command: PaneLaunchCommand,
    ) -> bmux_error::Result<Uuid>;

    fn focus_pane(
        &self,
        session_id: SessionId,
        direction: PaneFocusDirection,
    ) -> bmux_error::Result<Uuid>;

    fn focus_pane_target(
        &self,
        session_id: SessionId,
        target: &PaneSelector,
    ) -> bmux_error::Result<Uuid>;

    fn resize_pane(
        &self,
        session_id: SessionId,
        target: Option<PaneSelector>,
        direction: PaneResizeDirection,
        cells: u16,
    ) -> bmux_error::Result<()>;

    /// Sets the exact PTY dimensions for one pane without mutating the logical
    /// split layout. Worker runtimes use this for generation-fenced remote
    /// resize requests.
    fn set_pane_pty_size(
        &self,
        session_id: SessionId,
        pane_id: Uuid,
        rows: u16,
        cols: u16,
    ) -> bmux_error::Result<()>;

    /// Sends an operating-system process signal to the exact pane process.
    fn signal_pane_process(
        &self,
        session_id: SessionId,
        pane_id: Uuid,
        signal: PaneProcessSignal,
    ) -> bmux_error::Result<()>;

    fn close_pane(
        &self,
        session_id: SessionId,
        target: Option<PaneSelector>,
    ) -> bmux_error::Result<(Uuid, Option<RemovedRuntimeInfo>)>;

    fn restart_pane(
        &self,
        session_id: SessionId,
        target: Option<PaneSelector>,
    ) -> bmux_error::Result<Uuid>;

    fn toggle_zoom(&self, session_id: SessionId) -> bmux_error::Result<(Uuid, bool)>;

    // ── Floating pane lifecycle ────────────────────────────────────

    fn create_floating_pane(
        &self,
        session_id: SessionId,
        request: FloatingPaneRequest,
    ) -> bmux_error::Result<FloatingPaneRuntimeSummary>;

    /// The floating panes that belong to `session_id`, shown or not.
    fn list_floating_panes(
        &self,
        session_id: SessionId,
    ) -> bmux_error::Result<Vec<FloatingPaneRuntimeSummary>>;

    /// The floating panes `session_id` shows `client`, in the order they were
    /// created; those of every client or session may belong to another one.
    fn shown_floating_panes(
        &self,
        session_id: SessionId,
        client: Option<ClientId>,
    ) -> bmux_error::Result<Vec<FloatingPaneRuntimeSummary>>;

    /// Change a floating pane that `session_id` has, or that every client or
    /// session has.
    fn change_floating_pane(
        &self,
        session_id: SessionId,
        pane_id: Uuid,
        change: FloatingPaneChange,
    ) -> bmux_error::Result<FloatingPaneRuntimeSummary>;

    /// Hide every floating pane of `session_id`'s tab or, when all are
    /// hidden, show them. Their programs go on running.
    fn toggle_floating_panes(
        &self,
        session_id: SessionId,
    ) -> bmux_error::Result<FloatingPanesToggled>;

    /// Make a tiled pane floating, or a floating one tiled, keeping its
    /// program. The pane, and whether it is floating now.
    fn toggle_pane_floating(
        &self,
        session_id: SessionId,
        target: Option<PaneSelector>,
    ) -> bmux_error::Result<(Uuid, bool)>;

    /// The pane `client` has focused in `session_id` that is of every client
    /// or session, and the session it belongs to.
    fn shared_focus(&self, session_id: SessionId, client: ClientId) -> Option<(SessionId, Uuid)>;

    /// The session that has floating pane `pane_id`, if `session_id` may change
    /// it: that session itself, or the one that has a pane of every client or
    /// session.
    fn floating_owner(&self, session_id: SessionId, pane_id: Uuid) -> Option<SessionId>;

    /// `client`'s connection ended: its floating panes wait in their session
    /// for the next client that attaches there.
    fn release_client_floating_panes(&self, client: ClientId);

    // ── Pane I/O ───────────────────────────────────────────────────

    fn list_panes(&self, session_id: SessionId) -> bmux_error::Result<Vec<PaneSummary>>;

    fn pane_scrollback_metadata(
        &self,
        session_id: SessionId,
        pane_id: Uuid,
    ) -> Option<PaneScrollbackMetadata>;

    fn list_pane_processes(&self) -> Vec<PaneProcessIdentity>;
    /// Look at what runs in every pane now, unless that was done within the
    /// last second: while nothing asks, it is looked at less often.
    fn refresh_foregrounds(&self) -> RuntimeFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
    /// Every pane's foreground job (see [`ForegroundJob`]), or `None` when
    /// they cannot be observed now (the process table is unreadable): unknown
    /// jobs are not absent ones.
    fn foreground_jobs(&self) -> Option<Vec<ForegroundJob>> {
        None
    }
    /// Every pane's retained signals (see [`PaneSignals`]).
    fn pane_signals(&self) -> Vec<PaneSignals> {
        Vec::new()
    }
    /// The text a pane shows.
    fn pane_screen_text(&self, _session_id: SessionId, _pane_id: Uuid) -> Option<PaneScreenText> {
        None
    }
    fn pane_process_identity(
        &self,
        session_id: SessionId,
        pane_id: Uuid,
    ) -> Option<PaneProcessIdentity>;

    fn write_input(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        data: Vec<u8>,
    ) -> Result<(usize, Uuid), SessionRuntimeError>;

    fn write_input_to_pane(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        pane_id: Uuid,
        data: Vec<u8>,
    ) -> Result<usize, SessionRuntimeError>;

    /// Reads an absolute output cursor range for a pane without registering a
    /// connection-scoped client cursor. Returns the retained range and whether
    /// the requested cursor was repaired to the retention boundary.
    fn read_pane_output_at(
        &self,
        session_id: SessionId,
        pane_id: Uuid,
        cursor: u64,
        max_bytes: usize,
    ) -> Result<crate::OutputRead, SessionRuntimeError>;

    fn set_client_write_permission(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        allowed: bool,
    );

    fn client_can_write(&self, session_id: SessionId, client_id: ClientId) -> bool;

    fn read_output(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        max_bytes: usize,
    ) -> Result<Vec<u8>, SessionRuntimeError>;

    fn read_pane_output_batch(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        pane_ids: &[Uuid],
        max_bytes: usize,
    ) -> Result<Vec<AttachPaneChunk>, SessionRuntimeError>;

    /// Composite: clear the `output_dirty` flag on each requested pane,
    /// drain their per-client output, then re-check `output_dirty` to
    /// see if the PTY reader pushed additional data in between. Used by
    /// the `AttachPaneOutputBatch` IPC path so the client can know
    /// whether to keep draining before rendering.
    ///
    /// Returns `(chunks, output_still_pending)`. `reader` is how the output is taken (see
    /// [`OutputReader`]).
    fn attach_pane_output_batch_with_dirty_check(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        pane_ids: &[Uuid],
        max_bytes: usize,
        reader: OutputReader,
    ) -> (Result<Vec<AttachPaneChunk>, SessionRuntimeError>, bool);

    fn attach_grid_snapshot_state(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        pane_ids: &[Uuid],
        max_rows_per_pane: usize,
    ) -> Result<AttachGridSnapshotState, SessionRuntimeError>;

    fn attach_grid_window_state(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        windows: &[AttachPaneGridWindowRequest],
    ) -> Result<AttachGridWindowState, SessionRuntimeError>;

    /// Fetch JSON styled cells from one immutable pin; never falls back to live state.
    fn attach_history_slice(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_id: Uuid,
        _pin_id: (u64, Uuid),
        _position: (usize, usize),
        _limits: (usize, usize),
    ) -> Result<(Vec<u8>, usize, HistoryEnd), HistoryFetchError> {
        Err(HistoryFetchError::Unavailable)
    }

    /// Fetch JSON styled cells from one immutable pin; never falls back to live state.
    fn attach_main_row_slice(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_id: Uuid,
        _pin_id: (u64, Uuid),
        _position: (usize, usize),
        _limits: (usize, usize),
    ) -> Result<(Vec<u8>, usize, HistoryEnd), HistoryFetchError> {
        Err(HistoryFetchError::Unavailable)
    }

    /// Read consecutive slices of one immutable pin in one reply; never falls
    /// back to live state.
    fn attach_capture_slices(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_id: Uuid,
        _pin_id: (u64, Uuid),
        _request: &CaptureSlicesRequest,
    ) -> Result<CaptureSlices, HistoryFetchError> {
        Err(HistoryFetchError::Unavailable)
    }

    /// Search a pane's history for text, one bounded step at a time.
    fn attach_history_search(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_id: Uuid,
        _request: &HistorySearchRequest,
    ) -> Result<HistorySearchStep, HistoryFetchError> {
        Err(HistoryFetchError::Unavailable)
    }

    fn attach_scrollback_pin(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        pane_id: Uuid,
    ) -> Result<AttachPaneScrollbackPin, SessionRuntimeError>;

    fn attach_scrollback_unpin(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        pane_id: Uuid,
        pin_id: u64,
    ) -> Result<AttachPaneScrollbackUnpinAck, SessionRuntimeError>;

    /// Frames bringing `client_id`'s replicas of `pane_ids` level with their grids: one for each
    /// pane whose grid changed since that client's last frame of it (a reset frame for a pane it
    /// has none of yet), at most `max_history_lines` history lines in a reset frame. Returns the
    /// frames and whether more remain for the next call (a response budget was reached).
    /// `reader` is how the frames are taken (see [`OutputReader`]).
    fn attach_pane_frames(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        pane_ids: &[Uuid],
        max_history_lines: usize,
        reader: OutputReader,
    ) -> Result<(Vec<AttachPaneFrame>, bool), SessionRuntimeError>;

    /// Start `client_id`'s replicas of `pane_ids` over: each next frame is a reset frame.
    fn reset_attach_pane_frames(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        pane_ids: &[Uuid],
    ) -> Result<(), SessionRuntimeError>;

    /// Frames for an observer, as [`Self::attach_pane_frames`] makes them, of `targets`
    /// (session, pane) the client need not be attached to; targets that no longer exist are
    /// skipped. The caller authorizes the observer.
    fn observe_pane_frames(
        &self,
        client_id: ClientId,
        targets: &[(SessionId, Uuid)],
        max_history_lines: usize,
    ) -> Result<(Vec<AttachPaneFrame>, bool), SessionRuntimeError>;

    /// Start an observer's replicas of `targets` over: each next frame is a reset frame.
    fn reset_observed_pane_frames(
        &self,
        client_id: ClientId,
        targets: &[(SessionId, Uuid)],
    ) -> Result<(), SessionRuntimeError>;

    /// Composite: clear `image_dirty` on each pane, then compute image
    /// registry deltas per pane since the provided sequence numbers.
    /// Returns one `AttachPaneImageDelta` per pane in `pane_ids` order.
    /// When `session_id` is unknown, returns an empty vector.
    fn attach_pane_image_deltas(
        &self,
        session_id: SessionId,
        pane_ids: &[Uuid],
        since_sequences: &[u64],
        payload_codec: Option<&dyn bmux_ipc::compression::CompressionCodec>,
    ) -> Vec<bmux_attach_image_protocol::AttachPaneImageDelta>;

    // ── Attach lifecycle ───────────────────────────────────────────

    fn begin_attach(
        &self,
        session_id: SessionId,
        client_id: ClientId,
    ) -> Result<(), SessionRuntimeError>;

    fn end_attach(&self, session_id: SessionId, client_id: ClientId);

    fn set_attach_viewport(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
        cell_pixel_width: u16,
        cell_pixel_height: u16,
    ) -> Result<(u16, u16, u16, u16, u16, u16), SessionRuntimeError>;

    #[allow(
        clippy::too_many_arguments,
        reason = "retargeting atomically combines attach-open and viewport dimensions; grouping would churn the public trait more than it clarifies"
    )]
    fn retarget_attach_stream(
        &self,
        previous_session_id: Option<SessionId>,
        next_session_id: SessionId,
        client_id: ClientId,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
        cell_pixel_width: u16,
        cell_pixel_height: u16,
    ) -> Result<(u16, u16, u16, u16, u16, u16), SessionRuntimeError> {
        if let Some(previous_session_id) = previous_session_id
            && previous_session_id != next_session_id
        {
            self.end_attach(previous_session_id, client_id);
        }
        self.begin_attach(next_session_id, client_id)?;
        self.set_attach_viewport(
            next_session_id,
            client_id,
            cols,
            rows,
            top_inset,
            right_inset,
            bottom_inset,
            left_inset,
            cell_pixel_width,
            cell_pixel_height,
        )
    }

    fn apply_stored_attach_viewport(&self, session_id: SessionId);

    fn attach_layout_state(
        &self,
        session_id: SessionId,
        client_id: ClientId,
    ) -> Result<AttachLayoutState, SessionRuntimeError>;

    fn attach_snapshot_state(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        max_bytes_per_pane: usize,
    ) -> Result<AttachSnapshotState, SessionRuntimeError>;

    fn attach_pane_snapshot_state(
        &self,
        session_id: SessionId,
        client_id: ClientId,
        pane_ids: &[Uuid],
        max_bytes_per_pane: usize,
    ) -> Result<AttachPaneSnapshotState, SessionRuntimeError>;

    // ── Misc ───────────────────────────────────────────────────────

    fn pane_state(&self, session_id: SessionId, pane_id: Uuid) -> Option<PaneState>;
    fn pane_state_reason(&self, session_id: SessionId, pane_id: Uuid) -> Option<String>;

    /// Clear per-pane `output_dirty` atomic.
    fn clear_output_dirty(&self, session_id: SessionId, pane_id: Uuid);

    /// Clear per-pane `image_dirty` atomic.
    fn clear_image_dirty(&self, session_id: SessionId, pane_id: Uuid);

    fn client_is_attached(&self, session_id: SessionId, client_id: ClientId) -> bool;

    fn pane_output_has_pending(
        &self,
        session_id: SessionId,
        pane_id: Uuid,
        client_id: ClientId,
    ) -> bool;

    fn session_has_stored_viewport(&self, session_id: SessionId) -> bool;

    fn snapshot_session_runtime(&self, session_id: SessionId) -> Option<SessionRuntimeSnapshot>;

    /// Snapshot session runtimes for persistence, in order; a session
    /// without one is left out. Implementations may
    /// refresh runtime-derived fields (for example, inspected active
    /// commands / working directories) before returning the projections:
    /// for all sessions at once, as that may take a look at the whole machine.
    /// The default keeps simple implementors equivalent to the normal
    /// in-memory snapshot path.
    fn snapshot_session_runtimes_for_persistence(
        &self,
        session_ids: &[SessionId],
    ) -> bmux_error::Result<Vec<SessionRuntimeSnapshot>> {
        Ok(session_ids
            .iter()
            .filter_map(|session_id| self.snapshot_session_runtime(*session_id))
            .collect())
    }

    fn list_session_ids(&self) -> Vec<SessionId>;

    /// Shut down the runtime a `RemovedRuntimeInfo` describes (produced by
    /// `remove_runtime` / `remove_all_runtimes` / `close_pane`).
    fn shutdown_removed_runtime(&self, info: RemovedRuntimeInfo) -> RuntimeFuture<'_, ()>;

    /// Composite operation for the per-connection push loop: for the
    /// given `(session, pane, client)` triple, atomically:
    ///   1. Confirm the client is attached to the session,
    ///   2. Clear the pane's `output_dirty` flag,
    ///   3. Read up to `budget` bytes from the pane's output buffer
    ///      for the client's cursor,
    ///   4. Observe whether the pane is currently inside a DEC mode
    ///      2026 synchronized update (the reader-thread flag).
    ///
    /// Returns `(OutputRead, sync_update_active)` when the pane was
    /// found and the client is attached; `None` otherwise (caller
    /// should `continue` its loop).
    fn read_pane_output_for_push(
        &self,
        session_id: SessionId,
        pane_id: Uuid,
        client_id: ClientId,
        budget: usize,
    ) -> Option<(crate::OutputRead, bool)>;

    /// Lag-recovery: for each session the given `client_id` is
    /// attached to, bump its `attach_view_revision` by 1 and return
    /// the list of `(session_id, new_revision)` pairs.
    fn lag_recovery_bump_attach_view_for_client(
        &self,
        client_id: ClientId,
    ) -> Vec<(SessionId, u64)>;

    /// Bump the `attach_view_revision` for a single session. Returns
    /// the new revision, or `None` if the session is not present.
    fn bump_attach_view_revision(&self, session_id: SessionId) -> Option<u64>;

    /// Shell-integration root directory, if configured. Exposed for
    /// tests that verify the server's shell-integration wiring.
    fn shell_integration_root(&self) -> Option<std::path::PathBuf>;

    /// Test-only helper: force a pane into the "exited" state with the
    /// given reason string. Returns `true` when the pane was found and
    /// updated. Used by server tests that simulate process exit without
    /// spawning real PTYs.
    fn test_mark_pane_exited(&self, session_id: SessionId, pane_id: Uuid, reason: String) -> bool;
}

/// Registry newtype wrapping an `Arc<dyn SessionRuntimeManagerApi>`.
#[derive(Clone)]
pub struct SessionRuntimeManagerHandle(pub Arc<dyn SessionRuntimeManagerApi>);

impl SessionRuntimeManagerHandle {
    #[must_use]
    pub fn new<M: SessionRuntimeManagerApi + 'static>(manager: M) -> Self {
        Self(Arc::new(manager))
    }

    #[must_use]
    pub fn from_arc(manager: Arc<dyn SessionRuntimeManagerApi>) -> Self {
        Self(manager)
    }

    #[must_use]
    pub fn noop() -> Self {
        Self::new(NoopSessionRuntimeManager)
    }
}

/// Fallback no-op impl returned when the pane-runtime plugin is not
/// loaded. Every fallible method returns an error; every query-style
/// method returns the "empty" value.
#[derive(Debug, Default)]
pub struct NoopSessionRuntimeManager;

#[allow(unused_variables)]
impl SessionRuntimeManagerApi for NoopSessionRuntimeManager {
    fn start_runtime_within(
        &self,
        _session_id: SessionId,
        _budget: Option<std::time::Duration>,
    ) -> RuntimeFuture<'_, bmux_error::Result<()>> {
        Box::pin(std::future::ready(Err(bmux_error::err!(
            "pane-runtime plugin not active"
        ))))
    }
    fn restore_runtime(
        &self,
        _session_id: SessionId,
        _panes: &[PaneRuntimeMeta],
        _request: RestoreRuntimeRequest,
    ) -> bmux_error::Result<()> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn remove_runtime(&self, _session_id: SessionId) -> Option<RemovedRuntimeInfo> {
        None
    }
    fn remove_all_runtimes(&self) -> Vec<RemovedRuntimeInfo> {
        Vec::new()
    }
    fn session_exists(&self, _session_id: SessionId) -> bool {
        false
    }
    fn active_session_ids(&self) -> Vec<SessionId> {
        Vec::new()
    }
    fn split_pane(
        &self,
        _session_id: SessionId,
        _target: Option<PaneSelector>,
        _direction: PaneSplitDirection,
        _ratio_percent: u8,
    ) -> RuntimeFuture<'_, bmux_error::Result<Uuid>> {
        Box::pin(std::future::ready(Err(bmux_error::err!(
            "pane-runtime plugin not active"
        ))))
    }
    fn launch_pane(
        &self,
        _session_id: SessionId,
        _target: Option<PaneSelector>,
        _direction: PaneSplitDirection,
        _name: Option<String>,
        _command: PaneLaunchCommand,
    ) -> bmux_error::Result<Uuid> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn focus_pane(
        &self,
        _session_id: SessionId,
        _direction: PaneFocusDirection,
    ) -> bmux_error::Result<Uuid> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn focus_pane_target(
        &self,
        _session_id: SessionId,
        _target: &PaneSelector,
    ) -> bmux_error::Result<Uuid> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn resize_pane(
        &self,
        _session_id: SessionId,
        _target: Option<PaneSelector>,
        _direction: PaneResizeDirection,
        _cells: u16,
    ) -> bmux_error::Result<()> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn set_pane_pty_size(
        &self,
        _session_id: SessionId,
        _pane_id: Uuid,
        _rows: u16,
        _cols: u16,
    ) -> bmux_error::Result<()> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn signal_pane_process(
        &self,
        _session_id: SessionId,
        _pane_id: Uuid,
        _signal: PaneProcessSignal,
    ) -> bmux_error::Result<()> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn close_pane(
        &self,
        _session_id: SessionId,
        _target: Option<PaneSelector>,
    ) -> bmux_error::Result<(Uuid, Option<RemovedRuntimeInfo>)> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn restart_pane(
        &self,
        _session_id: SessionId,
        _target: Option<PaneSelector>,
    ) -> bmux_error::Result<Uuid> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn toggle_zoom(&self, _session_id: SessionId) -> bmux_error::Result<(Uuid, bool)> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn create_floating_pane(
        &self,
        _session_id: SessionId,
        _request: FloatingPaneRequest,
    ) -> bmux_error::Result<FloatingPaneRuntimeSummary> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn list_floating_panes(
        &self,
        _session_id: SessionId,
    ) -> bmux_error::Result<Vec<FloatingPaneRuntimeSummary>> {
        Ok(Vec::new())
    }
    fn shown_floating_panes(
        &self,
        _session_id: SessionId,
        _client: Option<ClientId>,
    ) -> bmux_error::Result<Vec<FloatingPaneRuntimeSummary>> {
        Ok(Vec::new())
    }
    fn change_floating_pane(
        &self,
        _session_id: SessionId,
        _pane_id: Uuid,
        _change: FloatingPaneChange,
    ) -> bmux_error::Result<FloatingPaneRuntimeSummary> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn toggle_floating_panes(
        &self,
        _session_id: SessionId,
    ) -> bmux_error::Result<FloatingPanesToggled> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn toggle_pane_floating(
        &self,
        _session_id: SessionId,
        _target: Option<PaneSelector>,
    ) -> bmux_error::Result<(Uuid, bool)> {
        bmux_error::bail!("pane-runtime plugin not active")
    }
    fn shared_focus(&self, _session_id: SessionId, _client: ClientId) -> Option<(SessionId, Uuid)> {
        None
    }
    fn floating_owner(&self, _session_id: SessionId, _pane_id: Uuid) -> Option<SessionId> {
        None
    }
    fn release_client_floating_panes(&self, _client: ClientId) {}
    fn list_panes(&self, _session_id: SessionId) -> bmux_error::Result<Vec<PaneSummary>> {
        Ok(Vec::new())
    }
    fn pane_scrollback_metadata(
        &self,
        _session_id: SessionId,
        _pane_id: Uuid,
    ) -> Option<PaneScrollbackMetadata> {
        None
    }
    fn list_pane_processes(&self) -> Vec<PaneProcessIdentity> {
        Vec::new()
    }
    fn pane_process_identity(
        &self,
        _session_id: SessionId,
        _pane_id: Uuid,
    ) -> Option<PaneProcessIdentity> {
        None
    }
    fn write_input(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _data: Vec<u8>,
    ) -> Result<(usize, Uuid), SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn write_input_to_pane(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_id: Uuid,
        _data: Vec<u8>,
    ) -> Result<usize, SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn read_pane_output_at(
        &self,
        _session_id: SessionId,
        _pane_id: Uuid,
        _cursor: u64,
        _max_bytes: usize,
    ) -> Result<crate::OutputRead, SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn set_client_write_permission(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _allowed: bool,
    ) {
    }
    fn client_can_write(&self, _session_id: SessionId, _client_id: ClientId) -> bool {
        true
    }
    fn read_output(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _max_bytes: usize,
    ) -> Result<Vec<u8>, SessionRuntimeError> {
        Ok(Vec::new())
    }
    fn read_pane_output_batch(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_ids: &[Uuid],
        _max_bytes: usize,
    ) -> Result<Vec<AttachPaneChunk>, SessionRuntimeError> {
        Ok(Vec::new())
    }
    fn attach_pane_output_batch_with_dirty_check(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_ids: &[Uuid],
        _max_bytes: usize,
        _reader: OutputReader,
    ) -> (Result<Vec<AttachPaneChunk>, SessionRuntimeError>, bool) {
        (Ok(Vec::new()), false)
    }
    fn attach_grid_snapshot_state(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_ids: &[Uuid],
        _max_rows_per_pane: usize,
    ) -> Result<AttachGridSnapshotState, SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn attach_grid_window_state(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _windows: &[AttachPaneGridWindowRequest],
    ) -> Result<AttachGridWindowState, SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn attach_scrollback_pin(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_id: Uuid,
    ) -> Result<AttachPaneScrollbackPin, SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn attach_scrollback_unpin(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_id: Uuid,
        _pin_id: u64,
    ) -> Result<AttachPaneScrollbackUnpinAck, SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }

    fn attach_pane_frames(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_ids: &[Uuid],
        _max_history_lines: usize,
        _reader: OutputReader,
    ) -> Result<(Vec<AttachPaneFrame>, bool), SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }

    fn observe_pane_frames(
        &self,
        _client_id: ClientId,
        _targets: &[(SessionId, Uuid)],
        _max_history_lines: usize,
    ) -> Result<(Vec<AttachPaneFrame>, bool), SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }

    fn reset_observed_pane_frames(
        &self,
        _client_id: ClientId,
        _targets: &[(SessionId, Uuid)],
    ) -> Result<(), SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }

    fn reset_attach_pane_frames(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_ids: &[Uuid],
    ) -> Result<(), SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn attach_pane_image_deltas(
        &self,
        _session_id: SessionId,
        _pane_ids: &[Uuid],
        _since_sequences: &[u64],
        _payload_codec: Option<&dyn bmux_ipc::compression::CompressionCodec>,
    ) -> Vec<bmux_attach_image_protocol::AttachPaneImageDelta> {
        Vec::new()
    }
    fn begin_attach(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
    ) -> Result<(), SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn end_attach(&self, _session_id: SessionId, _client_id: ClientId) {}
    fn set_attach_viewport(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _cols: u16,
        _rows: u16,
        _top_inset: u16,
        _right_inset: u16,
        _bottom_inset: u16,
        _left_inset: u16,
        _cell_pixel_width: u16,
        _cell_pixel_height: u16,
    ) -> Result<(u16, u16, u16, u16, u16, u16), SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn apply_stored_attach_viewport(&self, _session_id: SessionId) {}
    fn attach_layout_state(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
    ) -> Result<AttachLayoutState, SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn attach_snapshot_state(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _max_bytes_per_pane: usize,
    ) -> Result<AttachSnapshotState, SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn attach_pane_snapshot_state(
        &self,
        _session_id: SessionId,
        _client_id: ClientId,
        _pane_ids: &[Uuid],
        _max_bytes_per_pane: usize,
    ) -> Result<AttachPaneSnapshotState, SessionRuntimeError> {
        Err(SessionRuntimeError::NotFound)
    }
    fn pane_state(&self, _session_id: SessionId, _pane_id: Uuid) -> Option<PaneState> {
        None
    }
    fn pane_state_reason(&self, _session_id: SessionId, _pane_id: Uuid) -> Option<String> {
        None
    }
    fn clear_output_dirty(&self, _session_id: SessionId, _pane_id: Uuid) {}
    fn clear_image_dirty(&self, _session_id: SessionId, _pane_id: Uuid) {}
    fn client_is_attached(&self, _session_id: SessionId, _client_id: ClientId) -> bool {
        false
    }
    fn pane_output_has_pending(
        &self,
        _session_id: SessionId,
        _pane_id: Uuid,
        _client_id: ClientId,
    ) -> bool {
        false
    }
    fn session_has_stored_viewport(&self, _session_id: SessionId) -> bool {
        false
    }
    fn snapshot_session_runtime(&self, _session_id: SessionId) -> Option<SessionRuntimeSnapshot> {
        None
    }
    fn list_session_ids(&self) -> Vec<SessionId> {
        Vec::new()
    }
    fn shutdown_removed_runtime(&self, _info: RemovedRuntimeInfo) -> RuntimeFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
    fn read_pane_output_for_push(
        &self,
        _session_id: SessionId,
        _pane_id: Uuid,
        _client_id: ClientId,
        _budget: usize,
    ) -> Option<(crate::OutputRead, bool)> {
        None
    }
    fn lag_recovery_bump_attach_view_for_client(
        &self,
        _client_id: ClientId,
    ) -> Vec<(SessionId, u64)> {
        Vec::new()
    }
    fn bump_attach_view_revision(&self, _session_id: SessionId) -> Option<u64> {
        None
    }
    fn shell_integration_root(&self) -> Option<std::path::PathBuf> {
        None
    }
    fn test_mark_pane_exited(
        &self,
        _session_id: SessionId,
        _pane_id: Uuid,
        _reason: String,
    ) -> bool {
        false
    }
}
