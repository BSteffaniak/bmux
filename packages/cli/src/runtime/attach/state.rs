/// Retained contributions each owner may keep in one attach runtime's own
/// layout and surface registries.
const PRESENTATION_OWNER_CONTRIBUTIONS: usize = 64;

/// A render extension's pane layers on the push path: what publishes them and
/// what paints them.
pub struct DecorationLayers {
    pub publisher: bmux_attach_pipeline::render::published_layers::LayerPublisher,
    pub scenes:
        std::sync::Arc<bmux_attach_pipeline::render::published_pane_scenes::PublishedPaneScenes>,
}

use crate::input::RuntimeAction;
use bmux_appearance::RuntimeAppearance;
use bmux_attach_layout_protocol::{
    AttachInputModeState, AttachMouseProtocolState, AttachScene, AttachSurface,
};
pub use bmux_attach_pipeline::{
    AttachCursorState, AttachScrollbackCursor, AttachScrollbackPosition, PaneRect,
    PaneRenderBuffer, PaneScrollbackView, PaneScrollbackViews, ScrollbackPin,
};
use bmux_attach_pipeline::{
    DamageRect, FrameDamage, RetainedCompositor, RetainedFocusState, RetainedPointerRouter,
    TerminalGraphicsCache,
};
use bmux_attach_view_protocol::AttachLocalPresentationSnapshot;
use bmux_client::AttachLayoutState;
use bmux_config::{ClipboardRemoteSyncConfig, ClipboardRemoteSyncMode, MouseBehaviorConfig};
use bmux_control_catalog_plugin_api::control_catalog_state::{
    ContextRow, ContextSessionBinding, SessionRow,
};
use bmux_plugin::{AttachInputHook, AttachVisualProjectionUpdate, ExtensionRect};
use bmux_tabs_plugin_api::tabs_commands::PaneResizeDirection;
use bmux_tabs_plugin_api::tabs_list::TabListSnapshot;
use bmux_terminal::event::MouseEvent;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, Instant};
use switchy_uuid::Uuid;

use super::prompt_ui::AttachPromptState;

pub enum AttachEventAction {
    Send(Vec<u8>),
    Paste(String),
    PluginCommand {
        plugin_id: String,
        command_name: String,
        args: Vec<String>,
    },
    Mouse(MouseEvent),
    /// Input for the pane that types nothing: the release of a key it holds, or a modifier alone.
    /// It leaves a selection as it is.
    SendUntyped(Vec<u8>),
    /// Scroll mode kept keys from the pane: tell the user.
    KeptFromPane,
    Ui(RuntimeAction),
    Redraw,
    Detach,
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachUiMode {
    Normal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachExitReason {
    Detached,
    StreamClosed,
    /// The connection to the server failed (a transport I/O error): the
    /// attachment stopped cleanly and may be re-established on a new
    /// connection.
    ConnectionLost,
    /// The connection came back but the attached session no longer exists.
    SessionGone,
    Quit,
}

impl AttachExitReason {
    /// The stable name of this exit reason in logs and telemetry.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Detached => "detached",
            Self::StreamClosed => "stream_closed",
            Self::ConnectionLost => "connection_lost",
            Self::SessionGone => "session_gone",
            Self::Quit => "quit",
        }
    }

    /// Whether the attachment ended because the server side went away (its
    /// stream closed or the connection was lost), not by the user's choice.
    /// (An attachment that can reconnect does so in place before ending.)
    #[must_use]
    pub const fn server_went_away(self) -> bool {
        matches!(self, Self::StreamClosed | Self::ConnectionLost)
    }
}

/// When a link whose requests keep failing transiently (timing out) is
/// presumed dead rather than slow: a property of the connection kind, chosen
/// once when the attachment connects ([`Self::for_transport`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinkLiveness {
    /// The server shares this host: a link that stops answering is a slow
    /// server, never a dead link (its loss shows as a transport failure).
    #[default]
    Patient,
    /// A network path can die silently (no reset, no EOF; every request
    /// just times out): a run of transient failures with no successful round
    /// trip in between is presumed a lost connection, which reconnects in
    /// place.
    Presumed {
        /// Transient failures in a row that mean the link is lost.
        after_transient: u32,
        /// Transient failures for this long, with no round trip completing
        /// in between, mean the link is lost (however few there were).
        stall_window: Duration,
    },
}

impl LinkLiveness {
    /// A connector-backed (remote) link: lost after three transient failures
    /// in a row, or after transient failures for fifteen seconds (the remote
    /// transport's own idle timeout, which already ends a path whose
    /// keep-alives stop; this catches a stream that stalls on a live path).
    pub const REMOTE: Self = Self::Presumed {
        after_transient: 3,
        stall_window: Duration::from_secs(15),
    };

    /// The liveness policy of a link to a local server (`local_transport`)
    /// or through a transport connector.
    #[must_use]
    pub const fn for_transport(local_transport: bool) -> Self {
        if local_transport {
            Self::Patient
        } else {
            Self::REMOTE
        }
    }

    /// Whether `in_a_row` transient failures over `failing_for` mean the
    /// link is lost.
    #[must_use]
    pub fn presumes_lost(self, in_a_row: u32, failing_for: Duration) -> bool {
        match self {
            Self::Patient => false,
            Self::Presumed {
                after_transient,
                stall_window,
            } => in_a_row >= after_transient || failing_for >= stall_window,
        }
    }
}

/// How the attachment's server round trips have been going: the state the
/// attach failure policy (`ipc_policy`) keeps between failures.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttachLinkHealth {
    /// When transient failures mean the link is lost (the connection kind's).
    pub liveness: LinkLiveness,
    /// Transient failures (timeouts, unavailable server) since the last
    /// successful round trip.
    pub consecutive_transient: u32,
    /// When the first of [`Self::consecutive_transient`] happened.
    pub transient_since: Option<Instant>,
    /// The view may not match the server: rehydrate it at the next
    /// opportunity.
    pub resync_pending: bool,
    /// The earliest time the pending resync is attempted.
    pub resync_not_before: Option<Instant>,
    /// Resync attempts that failed since the last one that succeeded; spaces
    /// out the next attempt.
    pub resync_failures: u32,
    /// A retarget's outcome is unknown (its request failed after it may have
    /// reached the server): the resync asks the server what is attached
    /// instead of assuming the old target.
    pub retarget_unconfirmed: bool,
    /// Resyncs the server refused in a row.
    pub consecutive_rejected_resyncs: u32,
    /// Resyncs were refused [`Self::STALL_AFTER_REJECTED_RESYNCS`] times in a
    /// row: no more are tried until the user asks (this says why).
    pub stalled: Option<String>,
    /// The server said it is stopping: the connection dropping next is
    /// expected, and reconnecting must not start a server again.
    pub server_stopping: bool,
}

impl AttachLinkHealth {
    /// Transient failures in a row after which the server is reported as
    /// unresponsive rather than slow.
    pub const UNRESPONSIVE_AFTER: u32 = 3;
    const RESYNC_BASE_DELAY: Duration = Duration::from_millis(250);
    const RESYNC_MAX_DELAY: Duration = Duration::from_secs(5);

    /// Refused resyncs in a row after which they stop being retried on
    /// their own.
    pub const STALL_AFTER_REJECTED_RESYNCS: u32 = 5;

    /// The health of a new connection whose liveness policy is `liveness`.
    #[must_use]
    pub fn new(liveness: LinkLiveness) -> Self {
        Self {
            liveness,
            ..Self::default()
        }
    }

    /// A request completed: the server is answering again.
    pub const fn note_round_trip(&mut self) {
        self.consecutive_transient = 0;
        self.transient_since = None;
    }

    /// Record one transient failure at `now`; returns how many happened in a
    /// row.
    pub fn note_transient(&mut self, now: Instant) -> u32 {
        self.consecutive_transient = self.consecutive_transient.saturating_add(1);
        self.transient_since.get_or_insert(now);
        self.consecutive_transient
    }

    /// Whether the transient failures so far (as of `now`) mean the link is
    /// lost, by its [`LinkLiveness`].
    #[must_use]
    pub fn presumed_lost(&self, now: Instant) -> bool {
        let failing_for = self
            .transient_since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
        self.liveness
            .presumes_lost(self.consecutive_transient, failing_for)
    }

    #[must_use]
    pub const fn unresponsive(&self) -> bool {
        self.consecutive_transient >= Self::UNRESPONSIVE_AFTER
    }

    /// Schedule a resync; one already scheduled keeps its time.
    pub fn request_resync(&mut self) {
        self.resync_pending = true;
        self.resync_not_before
            .get_or_insert_with(switchy_time::instant_now);
    }

    /// When the pending resync is due, if one is pending.
    #[must_use]
    pub const fn resync_due(&self) -> Option<Instant> {
        if self.resync_pending {
            self.resync_not_before
        } else {
            None
        }
    }

    /// A resync brought the view level with the server.
    pub fn resync_succeeded(&mut self) {
        self.resync_pending = false;
        self.resync_not_before = None;
        self.resync_failures = 0;
        self.retarget_unconfirmed = false;
        self.note_round_trip();
        self.consecutive_rejected_resyncs = 0;
        self.stalled = None;
    }

    /// A resync attempt failed: try again after a growing delay, unless
    /// resyncs stalled.
    pub fn resync_failed(&mut self, now: Instant) {
        if self.stalled.is_some() {
            self.cancel_resync();
            return;
        }
        self.resync_pending = true;
        self.resync_failures = self.resync_failures.saturating_add(1);
        self.resync_not_before = Some(now + self.resync_delay());
    }

    /// The server refused a resync (`reason`); enough in a row stall them.
    pub fn note_resync_rejected(&mut self, reason: String) {
        self.consecutive_rejected_resyncs = self.consecutive_rejected_resyncs.saturating_add(1);
        if self.consecutive_rejected_resyncs >= Self::STALL_AFTER_REJECTED_RESYNCS {
            // A host's words, painted straight onto the terminal by the banner.
            self.stalled = Some(match bmux_cli_output::printable_line(&reason) {
                std::borrow::Cow::Borrowed(_) => reason,
                std::borrow::Cow::Owned(clean) => clean,
            });
        }
    }

    /// A resync failed some other way than being refused: the refusals are
    /// no longer in a row.
    pub const fn note_resync_not_rejected(&mut self) {
        self.consecutive_rejected_resyncs = 0;
    }

    /// The user asked to retry stalled resyncs: one attempt now. Another
    /// refusal stalls them again at once.
    pub fn retry_stalled(&mut self) {
        if self.stalled.take().is_some() {
            self.resync_failures = 0;
            self.resync_pending = true;
            self.resync_not_before = Some(switchy_time::instant_now());
        }
    }

    /// What the connection banner says about this link while it is
    /// connected, if anything.
    #[must_use]
    pub fn banner(&self) -> Option<super::connection_banner::ConnectionBanner> {
        use super::connection_banner::ConnectionBanner;
        if let Some(reason) = &self.stalled {
            return Some(ConnectionBanner::Stalled {
                reason: reason.clone(),
            });
        }
        self.unresponsive().then_some(ConnectionBanner::Degraded)
    }

    /// Nothing to resync (the attachment has no target).
    pub const fn cancel_resync(&mut self) {
        self.resync_pending = false;
        self.resync_not_before = None;
    }

    /// How long to wait before the next resync attempt: doubling from a
    /// quarter second per failed attempt, at most five seconds.
    #[must_use]
    pub fn resync_delay(&self) -> Duration {
        let factor = 1_u32 << self.resync_failures.min(5);
        Self::RESYNC_BASE_DELAY
            .saturating_mul(factor)
            .min(Self::RESYNC_MAX_DELAY)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachDirtySource {
    PaneOutput,
    LayoutChanged,
    FocusChanged,
    SceneChanged,
    PromptOverlay,
    HelpOverlay,
    AppearanceChanged,
    ManualRedraw,
    SnapshotHydration,
    AlternateScreenTransition,
    PluginCommand,
    UserAction,
    ActionDispatch,
    Mouse,
    Scrollback,
    Selection,
    ProfileChanged,
    FollowTargetChanged,
    /// Changes made while nobody could see the view.
    HiddenView,
}

impl AttachDirtySource {
    /// Whether full-frame damage from this source repairs the host screen: what the host shows
    /// may differ from what was presented (a user's redraw, a frame whose bytes did not reach
    /// the host), so the frame is painted over a blank screen and every cell is written again,
    /// even while a pane holds its rows back for a synchronized update.
    #[must_use]
    pub const fn repairs_host(self) -> bool {
        match self {
            Self::ManualRedraw => true,
            Self::PaneOutput
            | Self::LayoutChanged
            | Self::FocusChanged
            | Self::SceneChanged
            | Self::PromptOverlay
            | Self::HelpOverlay
            | Self::AppearanceChanged
            | Self::SnapshotHydration
            | Self::AlternateScreenTransition
            | Self::PluginCommand
            | Self::UserAction
            | Self::ActionDispatch
            | Self::Mouse
            | Self::Scrollback
            | Self::Selection
            | Self::ProfileChanged
            | Self::FollowTargetChanged
            | Self::HiddenView => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachDirtyKind {
    Pane,
    Overlay,
    FullFrame,
    Extension,
    PreciseDamage,
    LayoutRefresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachDirtyEvent {
    pub source: AttachDirtySource,
    pub kind: AttachDirtyKind,
    pub pane_id: Option<Uuid>,
}

#[allow(clippy::struct_excessive_bools)] // Dirty flags are independent repaint/fetch toggles.
#[derive(Debug, Clone)]
pub struct AttachDirtyFlags {
    pub layout_needs_refresh: bool,
    pub overlay_needs_redraw: bool,
    /// Owner-scoped retained surface snapshots changed and must be reconciled.
    pub retained_surfaces_need_reconcile: bool,
    pub pane_dirty_ids: BTreeSet<Uuid>,
    pub full_pane_redraw: bool,
    /// Generic surface/plugin-render damage. This asks render
    /// extensions to repaint their damaged regions without drawing the
    /// panes' rows again.
    pub extension_needs_redraw: bool,
    /// Precise frame damage computed by scene/layout reconciliation.
    pub precise_frame_damage: FrameDamage,
    /// Monotonic counter bumped whenever extensions, retained surfaces, or
    /// layout invalidations occur, used to invalidate cached extension input
    /// hooks without touching them on steady-state typing.
    pub extension_dirty_epoch: u64,
    /// Low-cardinality reasons that accumulated before the next rendered frame.
    pub dirty_events: Vec<AttachDirtyEvent>,
}

impl Default for AttachDirtyFlags {
    fn default() -> Self {
        Self {
            layout_needs_refresh: true,
            overlay_needs_redraw: false,
            retained_surfaces_need_reconcile: true,
            pane_dirty_ids: BTreeSet::new(),
            full_pane_redraw: true,
            extension_needs_redraw: true,
            precise_frame_damage: FrameDamage::default(),
            extension_dirty_epoch: 0,
            dirty_events: Vec::new(),
        }
    }
}

impl AttachDirtyFlags {
    fn push_event(
        &mut self,
        source: AttachDirtySource,
        kind: AttachDirtyKind,
        pane_id: Option<Uuid>,
    ) {
        self.dirty_events.push(AttachDirtyEvent {
            source,
            kind,
            pane_id,
        });
    }

    pub fn mark_pane_dirty(&mut self, pane_id: Uuid, source: AttachDirtySource) {
        self.pane_dirty_ids.insert(pane_id);
        self.push_event(source, AttachDirtyKind::Pane, Some(pane_id));
    }

    pub fn mark_overlay_dirty(&mut self, source: AttachDirtySource) {
        self.overlay_needs_redraw = true;
        self.push_event(source, AttachDirtyKind::Overlay, None);
    }

    pub fn mark_full_frame(&mut self, source: AttachDirtySource) {
        self.full_pane_redraw = true;
        self.push_event(source, AttachDirtyKind::FullFrame, None);
    }

    pub fn mark_retained_surfaces_dirty(&mut self, source: AttachDirtySource) {
        self.retained_surfaces_need_reconcile = true;
        self.extension_dirty_epoch = self.extension_dirty_epoch.wrapping_add(1);
        self.push_event(source, AttachDirtyKind::Extension, None);
    }

    pub fn mark_extension_dirty(&mut self, source: AttachDirtySource) {
        self.extension_needs_redraw = true;
        self.extension_dirty_epoch = self.extension_dirty_epoch.wrapping_add(1);
        self.push_event(source, AttachDirtyKind::Extension, None);
    }

    pub fn mark_surface_changed(&mut self, surface_id: Uuid, source: AttachDirtySource) {
        self.precise_frame_damage
            .mark_extension_surface_query(surface_id);
        self.extension_dirty_epoch = self.extension_dirty_epoch.wrapping_add(1);
        self.push_event(source, AttachDirtyKind::PreciseDamage, None);
    }

    pub fn mark_layout_refresh(&mut self, source: AttachDirtySource) {
        self.layout_needs_refresh = true;
        self.extension_dirty_epoch = self.extension_dirty_epoch.wrapping_add(1);
        self.push_event(source, AttachDirtyKind::LayoutRefresh, None);
    }

    pub fn mark_layout_frame_dirty(&mut self, source: AttachDirtySource) {
        self.mark_layout_refresh(source);
        self.mark_full_frame(source);
    }

    pub fn merge_precise_damage(&mut self, damage: &FrameDamage, source: AttachDirtySource) {
        if damage.is_empty() {
            return;
        }
        self.precise_frame_damage.merge_from(damage);
        self.push_event(source, AttachDirtyKind::PreciseDamage, None);
    }

    /// Replace what changed in panes by one full frame: nothing of it is drawn for now, and it
    /// must not pile up meanwhile. A host repair that is due stays one.
    pub fn fold_into_full_frame(&mut self) {
        let repair = self.full_frame_repairs_host();
        self.extension_needs_redraw |= !self.precise_frame_damage.is_empty();
        self.pane_dirty_ids.clear();
        self.precise_frame_damage = FrameDamage::default();
        self.dirty_events.clear();
        self.mark_full_frame(if repair {
            AttachDirtySource::ManualRedraw
        } else {
            AttachDirtySource::HiddenView
        });
    }

    #[must_use]
    pub fn dirty_events(&self) -> &[AttachDirtyEvent] {
        &self.dirty_events
    }

    #[must_use]
    pub fn frame_damage(&self, scene: &AttachScene) -> FrameDamage {
        let mut damage = if self.full_pane_redraw {
            FrameDamage::full_frame()
        } else {
            FrameDamage::default()
        };
        damage.merge_from(&self.precise_frame_damage);
        for pane_id in &self.pane_dirty_ids {
            damage.mark_content_surface(*pane_id);
        }
        if self.extension_needs_redraw {
            let _ = scene;
            damage.mark_extension_query();
        }
        if self.overlay_needs_redraw {
            damage.mark_overlay();
        }
        damage
    }

    /// Whether the pending full-frame damage includes a host repair
    /// ([`AttachDirtySource::repairs_host`]).
    #[must_use]
    pub fn full_frame_repairs_host(&self) -> bool {
        self.dirty_events
            .iter()
            .any(|event| event.kind == AttachDirtyKind::FullFrame && event.source.repairs_host())
    }

    #[must_use]
    pub fn needs_render(&self) -> bool {
        self.full_pane_redraw
            || self.retained_surfaces_need_reconcile
            || self.extension_needs_redraw
            || self.overlay_needs_redraw
            || !self.precise_frame_damage.is_empty()
            || !self.pane_dirty_ids.is_empty()
    }

    /// Whether the only pending render work is live `PaneOutput` for unfocused
    /// panes (no focused-pane damage, no layout/overlay/extension/full-frame/
    /// precise damage, and no user-driven dirty source such as selection or
    /// scrollback).
    #[must_use]
    pub fn is_background_pane_output_only(&self, focused_pane_id: Option<Uuid>) -> bool {
        let Some(focused_pane_id) = focused_pane_id else {
            return false;
        };
        if self.full_pane_redraw
            || self.layout_needs_refresh
            || self.retained_surfaces_need_reconcile
            || self.extension_needs_redraw
            || self.overlay_needs_redraw
            || !self.precise_frame_damage.is_empty()
            || self.pane_dirty_ids.is_empty()
            || self.pane_dirty_ids.contains(&focused_pane_id)
        {
            return false;
        }
        !self.dirty_events.is_empty()
            && self.dirty_events.iter().all(|event| {
                event.kind == AttachDirtyKind::Pane
                    && event.source == AttachDirtySource::PaneOutput
                    && event.pane_id != Some(focused_pane_id)
            })
    }

    /// Whether any unfocused pane currently has pending `PaneOutput` dirtiness.
    #[must_use]
    pub fn has_background_pane_output(&self, focused_pane_id: Option<Uuid>) -> bool {
        let Some(focused_pane_id) = focused_pane_id else {
            return false;
        };
        self.dirty_events.iter().any(|event| {
            event.kind == AttachDirtyKind::Pane
                && event.source == AttachDirtySource::PaneOutput
                && event
                    .pane_id
                    .is_some_and(|pane_id| pane_id != focused_pane_id)
        })
    }

    pub fn clear_frame_damage(&mut self) {
        self.full_pane_redraw = false;
        self.retained_surfaces_need_reconcile = false;
        self.extension_needs_redraw = false;
        self.overlay_needs_redraw = false;
        self.precise_frame_damage = FrameDamage::default();
        self.pane_dirty_ids.clear();
        self.dirty_events.clear();
    }
}

/// Where a frame places what it paints: the terminal size, the scene's surfaces and the open
/// overlays. Frames with equal geometry own the same cells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresentedGeometry {
    size: (u16, u16),
    surfaces: Vec<PresentedSurfaceGeometry>,
    overlays: [Option<bmux_attach_layout_protocol::AttachRect>; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PresentedSurfaceGeometry {
    id: Uuid,
    z: i32,
    rect: bmux_attach_layout_protocol::AttachRect,
    content_rect: bmux_attach_layout_protocol::AttachRect,
    visible: bool,
    opaque: bool,
}

impl PresentedGeometry {
    #[must_use]
    pub fn of(
        size: (u16, u16),
        scene: &AttachScene,
        help_overlay: Option<&AttachSurface>,
        prompt_overlay: Option<&AttachSurface>,
    ) -> Self {
        Self {
            size,
            surfaces: scene
                .surfaces
                .iter()
                .map(|surface| PresentedSurfaceGeometry {
                    id: surface.id,
                    z: surface.z,
                    rect: surface.rect,
                    content_rect: surface.content_rect,
                    visible: surface.visible,
                    opaque: surface.opaque,
                })
                .collect(),
            overlays: [
                help_overlay.map(|surface| surface.rect),
                prompt_overlay.map(|surface| surface.rect),
            ],
        }
    }

    /// Allocation-free check whether this geometry matches `(size, scene)` with
    /// no active host overlays.
    #[must_use]
    pub fn matches_no_overlays(&self, size: (u16, u16), scene: &AttachScene) -> bool {
        self.size == size
            && self.overlays == [None, None]
            && self.surfaces.len() == scene.surfaces.len()
            && self
                .surfaces
                .iter()
                .zip(&scene.surfaces)
                .all(|(prev, curr)| {
                    prev.id == curr.id
                        && prev.z == curr.z
                        && prev.rect == curr.rect
                        && prev.content_rect == curr.content_rect
                        && prev.visible == curr.visible
                        && prev.opaque == curr.opaque
                })
    }
}

/// Scalar fingerprint of inputs to `publish_attach_local_presentation`,
/// allowing steady-state iterations to skip snapshot construction with zero
/// heap allocations.
#[allow(clippy::struct_excessive_bools)] // Independent scalar presentation flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LocalPresentationFingerprint {
    pub(super) attached_id: Uuid,
    pub(super) attached_context_id: Option<Uuid>,
    pub(super) can_write: bool,
    pub(super) zoomed: bool,
    pub(super) help_open: bool,
    pub(super) prompt_active: bool,
    pub(super) scroll: ScrollPresentation,
    pub(super) scrollback_frozen: bool,
    pub(super) follow_target_id: Option<Uuid>,
    pub(super) follow_global: bool,
    pub(super) double_click_ms: u64,
    pub(super) viewport_cols: u16,
    pub(super) viewport_rows: u16,
    pub(super) control_catalog_revision: u64,
    pub(super) profile_revision: u64,
    pub(super) layouts_ptr: usize,
    pub(super) layouts_revision: u64,
    pub(super) events_ptr: usize,
    pub(super) keymap_ptr: usize,
    pub(super) dynamic_hash: u64,
}

/// Scalar fingerprint of inputs to `publish_attach_local_rows`, allowing
/// steady-state iterations to return in O(1) without locking surface
/// registries or resolving layout splits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LocalRowsFingerprint {
    pub(super) viewport_cols: u16,
    pub(super) viewport_rows: u16,
    pub(super) surfaces_ptr: usize,
    pub(super) surfaces_revision: u64,
    pub(super) layouts_ptr: usize,
    pub(super) layouts_revision: u64,
    pub(super) unresponsive: bool,
    pub(super) dynamic_hash: u64,
}

/// Snapshot of non-pane presentation state at the last committed frame, used
/// to validate whether the next frame is eligible for the content-only render
/// fast path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PresentedFastPathMeta {
    pub(super) surface_registry_ptr: usize,
    pub(super) surface_registry_revision: u64,
    pub(super) extension_registry_ptr: usize,
    pub(super) extension_registry_len: usize,
    pub(super) layout_registry_ptr: usize,
    pub(super) layout_registry_revision: u64,
    pub(super) render_capabilities: bmux_plugin::TerminalRenderCapabilities,
    pub(super) embeds_len: usize,
    pub(super) plugin_focus: RetainedFocusState,
}

/// Scalar invalidation fingerprint for cached extension input hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AttachInputHooksFingerprint {
    pub(super) extension_registry_ptr: usize,
    pub(super) extension_registry_len: usize,
    pub(super) surface_registry_ptr: usize,
    pub(super) surface_registry_revision: u64,
    pub(super) layout_registry_ptr: usize,
    pub(super) layout_registry_revision: u64,
    pub(super) decoration_layout_revision: u64,
    pub(super) control_catalog_revision: u64,
    pub(super) extension_dirty_epoch: u64,
    pub(super) attached_id: Uuid,
    pub(super) attached_context_id: Option<Uuid>,
}

/// Cached sorted extension input hooks paired with their invalidation
/// fingerprint so steady-state typing performs a zero-allocation slice check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CachedAttachInputHooks {
    pub(super) fingerprint: AttachInputHooksFingerprint,
    pub(super) hooks: Vec<AttachInputHook>,
}

/// Minimum interval between consecutive background-only pane repaints when no
/// recent local input is active (~30 fps).
pub const BACKGROUND_REPAINT_IDLE_INTERVAL: Duration = Duration::from_millis(33);

/// Minimum interval between consecutive background-only pane repaints while
/// local user input is active (~20 fps), keeping typing, cursor movement, and
/// pane navigation responsive during background pane output floods.
pub const BACKGROUND_REPAINT_ACTIVE_INPUT_INTERVAL: Duration = Duration::from_millis(50);

/// Minimum interval between consecutive background-only pane repaints under
/// heavy system/render load when no recent local input is active (~10 fps).
pub const BACKGROUND_REPAINT_HEAVY_LOAD_IDLE_INTERVAL: Duration = Duration::from_millis(100);

/// Minimum interval between consecutive background-only pane repaints under
/// heavy system/render load while local user input is active (~5 fps).
pub const BACKGROUND_REPAINT_HEAVY_LOAD_ACTIVE_INPUT_INTERVAL: Duration =
    Duration::from_millis(200);

/// Render duration above which the attach loop treats the host as under heavy
/// load and stretches background-only repaint intervals.
pub const BACKGROUND_REPAINT_SLOW_RENDER_THRESHOLD: Duration = Duration::from_millis(16);

/// Timer/loop scheduling lag above which the attach loop treats the host as
/// under heavy load and stretches background-only repaint intervals.
pub const BACKGROUND_REPAINT_SCHEDULING_LAG_THRESHOLD: Duration = Duration::from_millis(10);

/// Duration after a slow render or scheduling lag spike during which heavy-load
/// shedding remains active before decaying back to baseline intervals.
pub const BACKGROUND_REPAINT_HEAVY_LOAD_WINDOW: Duration = Duration::from_millis(500);

/// Duration after a local terminal input event during which local input is
/// treated as active for background-pane repaint pacing.
pub const BACKGROUND_REPAINT_ACTIVE_INPUT_WINDOW: Duration = Duration::from_millis(150);

/// Maximum number of consecutive times waiting host input may preempt a pending
/// render before a frame must be drawn (prevents render starvation under
/// continuous mouse motion or key repeat floods).
pub const MAX_PRE_RENDER_INPUT_PREEMPTIONS: u8 = 8;

/// Bounded pre-render input preemption tracker.
///
/// Right before painting a frame, if host input is already queued, the attach
/// loop yields to process that input first up to
/// [`MAX_PRE_RENDER_INPUT_PREEMPTIONS`] times in a row, after which a frame is
/// guaranteed to render and reset the streak.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreRenderInputPreemptor {
    streak: u8,
}

impl PreRenderInputPreemptor {
    /// Whether a pending render may yield to an already-queued host input event.
    #[must_use]
    pub const fn can_preempt(self) -> bool {
        self.streak < MAX_PRE_RENDER_INPUT_PREEMPTIONS
    }

    /// Record that a pending render yielded to host input.
    pub const fn record_preemption(&mut self) {
        self.streak = self.streak.saturating_add(1);
    }

    /// Reset the consecutive preemption streak after a frame renders.
    pub const fn reset(&mut self) {
        self.streak = 0;
    }

    /// Number of consecutive preemptions since the last rendered frame.
    #[cfg(test)]
    #[must_use]
    pub const fn streak(self) -> u8 {
        self.streak
    }
}

/// Lightweight pacing for unfocused-pane output floods with adaptive load
/// shedding.
///
/// Focused-pane updates, layout/focus changes, overlays, and user-driven
/// actions always bypass this pacer and render immediately. Only consecutive
/// background-only `PaneOutput` repaints are coalesced, with a bounded flush
/// deadline so deferred background output always paints promptly once a burst
/// subsides. When frame render times or scheduling lag indicate heavy load,
/// background-only repaint intervals automatically stretch so foreground
/// interactivity stays crisp.
#[derive(Debug, Clone, Default)]
pub struct BackgroundRepaintPacer {
    /// Last time local user input was received by the attach loop.
    last_local_input_at: Option<Instant>,
    /// Last time a rendered frame included background-pane `PaneOutput`.
    /// `None` until the first background-pane repaint, so isolated updates
    /// after startup or reconnect render immediately.
    last_background_render_at: Option<Instant>,
    /// Bounded deadline at which a deferred background-only repaint must flush.
    deferred_deadline: Option<Instant>,
    /// Exponentially weighted moving average of recent frame render times in
    /// microseconds (alpha = 1/4).
    ewma_render_us: u64,
    /// Last time a slow render (> 16 ms) or scheduling lag spike (> 10 ms)
    /// triggered heavy-load shedding.
    last_heavy_load_at: Option<Instant>,
}

impl BackgroundRepaintPacer {
    /// Record that local terminal/native user input was received at `now`.
    pub const fn note_local_input(&mut self, now: Instant) {
        self.last_local_input_at = Some(now);
    }

    /// Record the duration of a completed frame render at `now` to update
    /// adaptive load-shedding state.
    pub fn observe_render_duration(&mut self, duration: Duration, now: Instant) {
        let sample_us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        self.ewma_render_us = if self.ewma_render_us == 0 {
            sample_us
        } else {
            self.ewma_render_us
                .saturating_mul(3)
                .saturating_add(sample_us)
                / 4
        };
        let threshold_us =
            u64::try_from(BACKGROUND_REPAINT_SLOW_RENDER_THRESHOLD.as_micros()).unwrap_or(u64::MAX);
        if duration > BACKGROUND_REPAINT_SLOW_RENDER_THRESHOLD || self.ewma_render_us > threshold_us
        {
            self.last_heavy_load_at = Some(now);
        }
    }

    /// Record observed timer/loop scheduling lag at `now` to trigger adaptive
    /// load shedding when the event loop falls behind.
    pub fn observe_scheduling_lag(&mut self, lag: Duration, now: Instant) {
        if lag > BACKGROUND_REPAINT_SCHEDULING_LAG_THRESHOLD {
            self.last_heavy_load_at = Some(now);
        }
    }

    /// Whether adaptive load shedding is currently active at `now`.
    #[must_use]
    pub fn is_under_heavy_load(&self, now: Instant) -> bool {
        let threshold_us =
            u64::try_from(BACKGROUND_REPAINT_SLOW_RENDER_THRESHOLD.as_micros()).unwrap_or(u64::MAX);
        if self.ewma_render_us > threshold_us {
            return true;
        }
        self.last_heavy_load_at.is_some_and(|at| {
            now.saturating_duration_since(at) < BACKGROUND_REPAINT_HEAVY_LOAD_WINDOW
        })
    }

    /// The deadline at which a deferred background-only repaint should flush,
    /// if one is currently deferred.
    #[must_use]
    pub const fn deferred_deadline(&self) -> Option<Instant> {
        self.deferred_deadline
    }

    /// Disarm any pending deferred-repaint deadline (e.g. when its timer fires
    /// or a viewport update takes precedence).
    pub const fn clear_deferred_deadline(&mut self) {
        self.deferred_deadline = None;
    }

    /// Effective minimum interval between background-only repaints at `now`.
    #[must_use]
    pub fn interval_at(&self, now: Instant) -> Duration {
        let active_input = self.last_local_input_at.is_some_and(|at| {
            now.saturating_duration_since(at) < BACKGROUND_REPAINT_ACTIVE_INPUT_WINDOW
        });
        let heavy_load = self.is_under_heavy_load(now);
        match (heavy_load, active_input) {
            (true, true) => BACKGROUND_REPAINT_HEAVY_LOAD_ACTIVE_INPUT_INTERVAL,
            (true, false) => BACKGROUND_REPAINT_HEAVY_LOAD_IDLE_INTERVAL,
            (false, true) => BACKGROUND_REPAINT_ACTIVE_INPUT_INTERVAL,
            (false, false) => BACKGROUND_REPAINT_IDLE_INTERVAL,
        }
    }

    /// Decide whether a background-only repaint at `now` should be deferred.
    ///
    /// Returns `true` when deferred (and arms [`Self::deferred_deadline`] to a
    /// timestamp strictly after `now`), or `false` when the frame should render
    /// immediately.
    pub fn should_defer_background_only(&mut self, now: Instant) -> bool {
        let Some(last_render) = self.last_background_render_at else {
            self.deferred_deadline = None;
            return false;
        };
        let target = last_render + self.interval_at(now);
        if now < target {
            self.deferred_deadline = Some(target);
            true
        } else {
            self.deferred_deadline = None;
            false
        }
    }

    /// Record that a frame was rendered at `now`.
    ///
    /// `included_background_output` should be `true` when the rendered frame
    /// painted background-pane `PaneOutput` (either background-only or
    /// piggybacked on a focused/urgent frame).
    pub const fn record_render(&mut self, now: Instant, included_background_output: bool) {
        self.deferred_deadline = None;
        if included_background_output {
            self.last_background_render_at = Some(now);
        }
    }

    /// Clear pacing state (e.g. after reconnect).
    pub const fn reset(&mut self) {
        self.last_local_input_at = None;
        self.last_background_render_at = None;
        self.deferred_deadline = None;
        self.ewma_render_us = 0;
        self.last_heavy_load_at = None;
    }
}

/// Pane output the server pushes instead of this client reading it.
#[derive(Default)]
pub struct OutputPush {
    /// Panes whose frames are pushed.
    pub(super) panes: std::collections::BTreeSet<Uuid>,
    /// The server cannot push: frames are read instead, without asking again.
    pub(super) unsupported: bool,
    /// Asking failed without saying so (a slow server, say): when to ask again. Frames are
    /// read meanwhile.
    pub(super) retry: super::background_call::Backoff,
    /// Pushed frames not yet applied.
    pub(super) received: Vec<crate::pane_runtime_client::PaneFrameResult>,
    /// The server cannot pace pushes (`attach-paced-frames-v1`): they are pushed unpaced.
    pub(super) paced_unsupported: bool,
    /// Pushes are paced (and a replica started over is sent its reset frame by push).
    pub(super) paced: bool,
    /// Pushed panes whose replicas this client started over, until their reset frames arrive.
    pub(super) awaiting_reset: std::collections::BTreeSet<Uuid>,
    /// The latest paced push received (stream, sequence), not yet reported applied. Reports are
    /// cumulative and streams only grow, so reporting this one reports every earlier one.
    pub(super) unreported: Option<(u64, u64)>,
}

impl OutputPush {
    /// Asking for the frames of `wanted` failed at `now`, which does not say that the server
    /// cannot push: it is asked again later. Panes pushed before still are; others are read.
    pub(super) fn failed(&mut self, wanted: &std::collections::BTreeSet<Uuid>, now: Instant) {
        self.panes.retain(|pane_id| wanted.contains(pane_id));
        self.retry.failed(now);
    }

    /// A paced push of `stream` numbered `sequence` was received with these frames.
    pub(super) fn receive_paced(
        &mut self,
        stream: u64,
        sequence: u64,
        frames: Vec<crate::pane_runtime_client::PaneFrameResult>,
    ) {
        self.received.extend(frames);
        // Stream 0 is a push sent outside any stream: nothing to report.
        if stream != 0
            && self
                .unreported
                .is_none_or(|latest| (stream, sequence) > latest)
        {
            self.unreported = Some((stream, sequence));
        }
    }

    /// The received frames, to apply now, and the push to report applied once they are.
    pub(super) fn take_received(
        &mut self,
    ) -> (
        Vec<crate::pane_runtime_client::PaneFrameResult>,
        Option<(u64, u64)>,
    ) {
        (std::mem::take(&mut self.received), self.unreported.take())
    }
}

/// Runs of left-button presses on one cell of one pane: a second press there soon after
/// selects the word, a third the line.
#[derive(Debug, Clone, Default)]
pub struct PaneClickCounter {
    last: Option<(
        Uuid,
        bmux_attach_pipeline::AttachScrollbackPosition,
        Instant,
        u8,
    )>,
}

impl PaneClickCounter {
    /// Count a press on `position` in `pane` at `now`: its place in the run (1, 2 or 3; a
    /// fourth press starts a new run).
    pub fn press(
        &mut self,
        pane: Uuid,
        position: bmux_attach_pipeline::AttachScrollbackPosition,
        now: Instant,
    ) -> u8 {
        let count = match self.last {
            Some((last_pane, last_position, at, count))
                if last_pane == pane
                    && last_position == position
                    && now.saturating_duration_since(at) <= ClickCounter::INTERVAL
                    && count < 3 =>
            {
                count + 1
            }
            _ => 1,
        };
        self.last = Some((pane, position, now, count));
        count
    }
}

/// Counts presses of one button on one region in quick succession: double and
/// triple clicks, timed by the host for every producer.
#[derive(Debug, Default)]
pub struct ClickCounter {
    last: Option<(
        bmux_plugin::surface::PluginSurfaceRegionId,
        Option<bmux_attach_pipeline::RetainedPointerButton>,
        // simulation-safe: only names the type; every reading is `switchy_time`'s
        std::time::Instant,
        u8,
    )>,
}

impl ClickCounter {
    /// Longest gap between presses of one run.
    pub const INTERVAL: std::time::Duration = std::time::Duration::from_millis(400);

    /// Count a press at `now` and return its place in the run (1, 2 or 3; a
    /// fourth press starts a new run).
    pub fn press(
        &mut self,
        region: Option<bmux_plugin::surface::PluginSurfaceRegionId>,
        button: Option<bmux_attach_pipeline::RetainedPointerButton>,
        // simulation-safe: only names the type; every reading is `switchy_time`'s
        now: std::time::Instant,
    ) -> u8 {
        let Some(region) = region else {
            self.last = None;
            return 1;
        };
        let count = match &self.last {
            Some((last, last_button, at, count))
                if *last == region
                    && *last_button == button
                    && now.saturating_duration_since(*at) <= Self::INTERVAL
                    && *count < 3 =>
            {
                count + 1
            }
            _ => 1,
        };
        self.last = Some((region, button, now, count));
        count
    }
}

/// One plugin surface lowered into the retained graph, and what it was lowered from.
pub struct LoweredPluginSurface {
    pub source: std::sync::Arc<bmux_plugin::surface::PluginSurface>,
    pub rect: bmux_plugin::ExtensionRect,
    pub viewport: bmux_attach_pipeline::DamageRect,
    /// The regions hovered, pressed and focused when it was lowered (owner-local ids).
    pub interaction: [Option<String>; 3],
    /// The theme its tokens resolved with.
    pub theme: bmux_presentation_scene::ThemeColors,
    pub lowered: Option<std::sync::Arc<bmux_attach_pipeline::RetainedSurface>>,
}

impl LoweredPluginSurface {
    #[must_use]
    pub fn lowered_from(
        &self,
        source: &std::sync::Arc<bmux_plugin::surface::PluginSurface>,
        rect: bmux_plugin::ExtensionRect,
        viewport: bmux_attach_pipeline::DamageRect,
        interaction: &[Option<String>; 3],
        theme: &bmux_presentation_scene::ThemeColors,
    ) -> bool {
        std::sync::Arc::ptr_eq(&self.source, source)
            && self.rect == rect
            && self.viewport == viewport
            && self.interaction == *interaction
            && self.theme == *theme
    }
}

/// See [`AttachViewState::scroll_presentation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ScrollPresentation {
    viewed: bool,
    holds_input: bool,
}

impl ScrollPresentation {
    pub(super) const fn holds_input(self) -> bool {
        self.holds_input
    }
}

#[allow(clippy::struct_excessive_bools)]
pub struct AttachViewState {
    /// How server round trips have been going (attach failure policy state).
    pub link: AttachLinkHealth,
    /// A request failed because the attach stream is gone.
    pub(super) stream_gone: bool,
    /// Cached per-connection pointer-grid capability probe result (`None` until
    /// probed on this connection; reset on reconnect).
    pub(super) pointer_grid_available: Option<bool>,
    /// Set when snapshot hydration (such as a retarget) already populated
    /// `cached_layout_state` and refreshed viewport ownership, so the attach
    /// loop runs post-layout synchronization (extension layout notification,
    /// scroll-mode resync, stale image reset) without re-fetching
    /// `attach-layout-state` or `current-viewport-owner`.
    pub(super) post_hydration_layout_sync_pending: bool,
    /// Session and timestamp of a just-completed retarget hydration whose own
    /// server-emitted `AttachViewChanged` event should record its revision
    /// without scheduling a redundant layout refetch.
    pub(super) retarget_settled_view_change: Option<(Uuid, Instant)>,
    /// Deferred status-catalog refresh scheduled off the pre-render critical
    /// path (e.g. after a retarget) and executed after the next frame paints.
    pub(super) catalog_needs_refresh: bool,
    /// The catalog said it changed: once it is read, follow this context to the session it is
    /// now in.
    pub(super) catalog_needs_reconcile: bool,
    /// Cached sorted extension input hooks, invalidated on extension/scene/layout
    /// changes so steady-state typing does a zero-allocation slice check.
    pub(super) cached_input_hooks: Option<CachedAttachInputHooks>,
    /// Pane frames pushed by the server.
    pub(super) output_push: OutputPush,
    /// Lightweight repaint pacer for unfocused-pane output floods.
    pub(super) background_repaint_pacer: BackgroundRepaintPacer,
    /// The server said this client's input producer barriers changed.
    pub(super) producer_barriers_changed: bool,
    /// Whether each pane may set the clipboard (OSC 52), as answered under the `ask` policy;
    /// the answer holds while attached.
    pub(super) clipboard_permissions: std::collections::BTreeMap<Uuid, bool>,
    /// `clipboard.osc52` of the configuration this attachment loaded, so a frame
    /// carrying OSC 52 writes never reads the configuration from disk.
    pub(super) clipboard_osc52_policy: bmux_config::ClipboardOsc52Policy,
    /// The configuration in use. Whatever needs a setting reads it here, never from the disk.
    pub(super) config: super::live_config::ConfigSnapshot,
    /// The plugins the server runs with their previous settings, and why.
    pub(super) refused_settings:
        BTreeMap<String, bmux_plugin_sdk::host_points::host_plugin_settings::RefusedSettings>,
    /// The profile the user selected, until the attachment writes it to its configuration.
    pub(super) selected_profile: Option<String>,
    /// Where copies go, and what the outer terminal has yet to be given of them.
    pub(super) terminal_copies: super::terminal_copy::TerminalCopies,
    /// Opt-in end-to-end latency log for replayed frames.
    pub(super) replay_log: super::replay_log::ReplayLog,
    /// Presents frames on the host through a `bmux_tui` terminal from what the renderer captures.
    pub(super) terminal_presenter: bmux_attach_pipeline::frame_presenter::FramePresenter,
    /// The colors `terminal_presenter` shows in place of the terminal's own.
    pub(super) terminal_colors: bmux_appearance::RuntimeTerminalColors,
    /// The default colors the host terminal said it has when asked at the start.
    pub(super) host_colors: bmux_tui::capabilities::TerminalColorReport,
    /// The frame being rendered is presented through `terminal_presenter`.
    pub(super) presenting: bool,
    /// Render extensions' retained intent, sampled before each frame.
    pub(super) retained_extensions: bmux_attach_pipeline::retained_extensions::RetainedExtensions,
    pub(super) prepared_extensions:
        Option<std::sync::Arc<[std::sync::Arc<dyn bmux_plugin::AttachRenderExtension>]>>,
    pub(super) presentation_only: bool,
    pub(super) allow_retarget: bool,
    pub(super) viewport_guard: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    /// The host's name for this client in "sized by" hints, when it has one.
    pub(super) client_label: Option<String>,
    /// Whether this terminal has focus (focus reporting; assumed until told
    /// otherwise). Resizing a focused terminal takes the session's size.
    pub(super) terminal_focused: bool,
    /// Whether this client's view can be seen at all (a native window's occlusion and
    /// suspension), and what the server was last told of it.
    pub(super) view_visibility: super::view_visibility::ViewVisibility,
    /// Who sizes the attached session, as last asked; `None` before asking,
    /// or when the server does not say.
    pub(super) viewport_ownership: Option<crate::pane_runtime_client::ViewportOwnership>,
    /// The server lacks `attach-viewport-owner-v1`: stop asking.
    pub(super) viewport_ownership_unsupported: bool,
    pub(super) presentation: bmux_tui::presentation::PresentationState,
    pub(super) observer: Option<super::observer::AttachObserverPublisher>,
    /// Interaction and metadata projections of the retained compositor the observer's frames
    /// carry, kept while the compositor's surfaces are unchanged.
    pub(super) projection_cache: super::observer::ProjectionCache,
    pub async_services: Option<bmux_plugin::AsyncServiceClient>,
    pub presentation_events: std::sync::Arc<bmux_plugin::EventBus>,
    /// What plugins post for this terminal, and whether it has focus.
    pub attach_alerts:
        Option<std::sync::Arc<switchy_thread::sync::RwLock<bmux_plugin::AttachAlerts>>>,
    /// One decoration generation per attach; layout revisions never use process state.
    pub(super) committed_source: Option<super::committed_source::CommittedSource>,
    pub observation_only: bool,
    /// The connection reached its server without a transport connector, so
    /// the server shares this machine. Set from the live client at attach and
    /// on every reconnect; never from config, which a reload could change.
    pub(super) local_transport: bool,
    /// The connection requires service contracts, as bterm's do: such an attachment has never
    /// handed over its clipboard, and does not start to unasked.
    pub(super) keeps_clipboard: bool,
    /// A read-only attachment (see `AttachTerminal::read_only`).
    pub read_only: bool,
    pub decoration_lifetime: Uuid,
    pub decoration_layout_revision: u64,
    /// The server draws nothing around panes: this client draws plain borders.
    pub plain_borders: bool,
    pub presentation_extensions: std::sync::Arc<bmux_plugin::RenderExtensionRegistry>,
    /// Paints pane-attached published surfaces through the retained extension
    /// pipeline; rebuilt only when `presentation_surfaces` is replaced.
    pub(super) pane_scenes: Option<
        std::sync::Arc<bmux_attach_pipeline::render::published_pane_scenes::PublishedPaneScenes>,
    >,
    /// The pane decoration, published each frame as pane-attached surfaces of
    /// its own registry and painted through them.
    pub(super) decoration_layers: Option<DecorationLayers>,
    /// The client's own overlays (help, prompt), published as a runtime view.
    pub(super) host_views: super::host_views::HostViews,
    pub presentation_layouts: std::sync::Arc<bmux_plugin::layout::PluginLayoutRegistry>,
    pub presentation_allocations: std::sync::Arc<bmux_plugin::layout::AllocationRegistry>,
    pub presentation_surfaces: std::sync::Arc<bmux_plugin::surface::PluginSurfaceRegistry>,
    pub presentation_input: std::sync::Arc<bmux_plugin::AttachPresentationInputRegistry>,
    pub self_client_id: Option<Uuid>,
    /// Command runtime (registry, roots and runtime owner) this attachment
    /// executes caller-process plugin commands with. Selected once at attach
    /// entry and moved explicitly to every command worker.
    pub(in crate::runtime) command_state:
        Option<crate::runtime::plugin_runtime::RuntimeCommandState>,
    /// Frontend plugin instances this attachment owns for its lifetime,
    /// activated with the attachment's own prompt/action channels.
    pub(in crate::runtime) owned_frontends:
        Option<std::sync::Arc<crate::runtime::plugin_runtime::OwnedFrontends>>,
    pub attached_id: Uuid,
    pub attached_context_id: Option<Uuid>,
    pub can_write: bool,
    /// The attachment has no input target: its selection was cleared. The
    /// attach keeps running (presentations, key bindings, prompts and plugin
    /// commands), but nothing is sent to panes and input already queued for
    /// them is dropped. `attached_id` only names the last stream target.
    /// Retargeting to a context resumes.
    pub input_suspended: bool,
    pub outer_paste_capture_enabled: bool,
    pub ui_mode: AttachUiMode,
    /// Last client-local presentation snapshot published by this attach. The
    /// revision advances only when semantic presentation state changes.
    pub local_presentation: Option<AttachLocalPresentationSnapshot>,
    /// Allocation-free fingerprint of the last published local presentation.
    pub(super) last_local_presentation_fingerprint: Option<LocalPresentationFingerprint>,
    /// Allocation-free fingerprint of the last published attach-local rows.
    pub(super) last_local_rows_fingerprint: Option<LocalRowsFingerprint>,
    /// Incremented on profile switch so keymap-derived presentation hints refresh.
    pub(super) profile_revision: u64,
    #[cfg(test)]
    pub(super) local_presentation_rebuilds: u64,
    #[cfg(test)]
    pub(super) local_rows_rebuilds: u64,
    #[cfg(test)]
    pub(super) content_only_fast_path_renders: u64,
    pub active_mode_id: String,
    /// The key that leaves scroll mode, as shown to the user.
    pub scroll_exit_key: Option<String>,
    /// The status that says input was kept from the pane, until it no longer is.
    pub(super) input_kept_status: Option<String>,
    /// Per-pane scrollback view positions. A pane is in scrollback if and only
    /// if it has an entry here, so the state cannot follow focus between panes.
    ///
    /// Scrollback history itself lives on the server (pane-runtime plugin);
    /// these are just this client's per-pane view offsets into that history.
    pub(super) captured_alternate: BTreeSet<Uuid>,
    pub pane_scrollback: PaneScrollbackViews,
    /// Views of panes that left what this client shows, and whether each shows a captured
    /// alternate screen. A pane may have moved to another tab, which this client then shows:
    /// the server keeps the capture until the client shows a session without that pane.
    departed_scrollback: std::collections::BTreeMap<Uuid, (PaneScrollbackView, bool)>,
    pub(super) decoded_history: std::collections::BTreeMap<
        Uuid,
        std::sync::Arc<
            switchy_async::sync::Mutex<crate::pane_runtime_client::CapturedHistoryCache>,
        >,
    >,
    pub(super) scroll_started: std::collections::BTreeMap<Uuid, (Instant, Instant)>,
    pub(super) scroll_boundary: std::collections::BTreeMap<Uuid, super::scrollback_fetch::Boundary>,
    pub(super) pending_scroll: std::collections::BTreeMap<Uuid, usize>,
    pub(super) history_prefetch: std::collections::VecDeque<super::scrollback_fetch::Request>,
    pub(super) scrollback_fetch: Option<super::scrollback_fetch::Fetch>,
    pub(super) scrollback_cache: super::scrollback_cache::ScrollbackCache,
    /// A selection being copied from the history.
    /// No two of them have a destination in common: the newest copy takes it from the others.
    pub(super) history_copies: Vec<super::history_copy::HistoryCopy>,
    /// A copy asked for before the view got to where it was scrolled.
    pub(super) deferred_copy: Option<DeferredCopy>,
    /// Panes whose frozen window is to be read again: images it lacks have arrived.
    pub(super) history_images_due: std::collections::BTreeSet<Uuid>,
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    pub(super) held_images: super::held_images::HeldImages,
    /// What is looked for in a scrollback view.
    pub(super) search: Option<super::history_search::HistorySearch>,
    /// The text looked for last, and whether towards newer rows.
    pub(super) last_search: Option<(String, bool)>,
    /// The scrollback cursor's way from word to word.
    pub(super) word_moves: Option<super::word_motion::WordMoves>,
    /// Set when leaving frozen scrollback so the next post-event pass drains
    /// output from the preserved per-client server cursor even if the pane has
    /// gone quiet and no fresh output event arrives.
    pub scrollback_replay_pending: bool,
    /// Captures of views left since the server was last told to free them.
    pub left_scrollback_pins: Vec<(Uuid, ScrollbackPin)>,
    pub prompt: AttachPromptState,
    pub(super) answer_hold: super::prompt_ui::AnswerHold,
    pub transient_status: Option<String>,
    pub transient_status_until: Option<Instant>,
    /// The status in the rows last published for a frame to draw.
    pub(super) published_status: Option<String>,
    /// Display time owed to the current status. Its expiry starts when a
    /// frame first presents it, so a slow frame cannot consume it unseen.
    pub transient_status_ttl: Option<Duration>,
    pub control_catalog_revision: u64,
    /// Latest ordered window list received from the tabs-plugin
    /// `tabs-list` state channel. `None` until the first snapshot
    /// arrives (or when the plugin is absent, in which case the tab
    /// bar falls back to rendering `cached_contexts` in raw server
    /// order). Updated by the attach loop whenever the plugin
    /// publishes a new value via `publish_tab_list_snapshot`.
    pub cached_tab_list: Option<Arc<TabListSnapshot>>,
    pub cached_contexts: Vec<ContextRow>,
    pub cached_sessions: Vec<SessionRow>,
    pub cached_context_session_bindings: Vec<ContextSessionBinding>,
    /// Execution incarnations, rotated on authoritative restart rather than output.
    pub image_execution_incarnations: BTreeMap<Uuid, Uuid>,
    /// Viewport selected by the attach driver, never inferred from outer stdout.
    pub driver_geometry: Option<super::input::TerminalGeometry>,
    pub(super) pane_zoom: super::pane_zoom_native::PaneZoomState,
    /// What the frontend shows beyond colors, when it says (a native renderer shows
    /// everything); otherwise detected from the host terminal's environment.
    pub(super) output_features: Option<bmux_tui::capabilities::TerminalOutputFeatures>,
    pub pane_buffers: BTreeMap<Uuid, PaneRenderBuffer>,
    pub scoped_pane_appearances: BTreeMap<Uuid, RuntimeAppearance>,
    pub terminal_graphics_cache: TerminalGraphicsCache,
    /// Cached remote clipboard sync settings (initialized from attach config and
    /// refreshed on profile switch) so hot input handling never reads disk.
    pub clipboard_remote_sync: ClipboardRemoteSyncConfig,
    pub clipboard_sync_state: ClipboardSyncState,
    /// In-flight background local clipboard read spawned off the hot input path.
    pub(super) pending_clipboard_read: Option<PendingClipboardRead>,
    /// Requests to a native host's clipboard that are not answered yet.
    pub(super) clipboard_work: super::native_clipboard::ClipboardWork,
    /// Large input on its way to panes, and what waits behind it.
    pub(super) pane_transfers: super::pane_transfers::PaneTransfers,
    pub pane_mouse_protocol_hints: BTreeMap<Uuid, AttachMouseProtocolState>,
    pub pane_input_mode_hints: BTreeMap<Uuid, AttachInputModeState>,
    pub cached_layout_state: Option<AttachLayoutState>,
    pub(super) pointer_layout: Option<AttachLayoutState>,
    pub(super) pointer_admission: super::pointer_admission::PointerAdmission,
    pub last_attach_view_revision: Option<(Uuid, u64)>,
    pub retained_compositor: RetainedCompositor,
    /// IDs of owner-scoped plugin surfaces committed into the retained graph.
    pub retained_plugin_surface_ids: BTreeSet<Uuid>,
    /// Live content plugin surfaces embed, where it shows: added to each layout
    /// the server sends as content surfaces of the scene.
    pub embeds: Vec<bmux_attach_pipeline::PlacedEmbed>,
    /// The interactive embedded content that has keyboard focus, which this
    /// client shows as its focused pane (the server's focus is unchanged).
    pub embed_focus: Option<Uuid>,
    /// Terminals plugins drive, followed for the embeds that show them.
    pub terminal_outputs: super::terminal_outputs::TerminalOutputs,
    /// Each plugin surface as last lowered, kept while its published surface,
    /// placement and the viewport are unchanged: reconciling the root surfaces
    /// re-lowers only the ones that changed.
    pub(super) plugin_lowering: switchy_thread::sync::Mutex<BTreeMap<Uuid, LoweredPluginSurface>>,
    /// Presses in quick succession on one region, counted for producers.
    pub(super) clicks: ClickCounter,
    /// The colors theme tokens resolve to, from the runtime appearance.
    pub(super) theme: bmux_presentation_scene::ThemeColors,
    pub plugin_pointer_router: Box<RetainedPointerRouter>,
    pub plugin_focus: RetainedFocusState,
    /// Whether the panes were last drawn as unfocused, as a plugin region has the keyboard.
    pub panes_look_unfocused: bool,
    /// The region its owner was last told has keyboard focus, and its endpoint
    /// then: what a focus change must notify, even after the region is gone.
    pub notified_plugin_focus: Option<(
        bmux_plugin::surface::PluginSurfaceRegionId,
        bmux_plugin::AttachInputEndpoint,
    )>,
    /// Opaque overlay coverage used to occlude pane terminal graphics on the
    /// previous retained frame. Content-only edits within stable bounds must
    /// not invalidate every pane extension.
    pub opaque_overlay_rects: Vec<ExtensionRect>,
    pub last_help_overlay_surface: Option<AttachSurface>,
    pub last_prompt_overlay_surface: Option<AttachSurface>,
    pub last_cursor_state: Option<AttachCursorState>,
    /// Where the last presented frame placed its surfaces; a frame with other geometry repaints
    /// cells no surface of the previous frame owned.
    pub(super) last_presented_geometry: Option<PresentedGeometry>,
    /// Non-pane metadata at the last committed frame, validating content-only fast-path reuse.
    pub(super) last_fast_path_meta: Option<PresentedFastPathMeta>,
    /// Pointer intent resolved from committed interaction metadata.
    pub(super) pointer_shape: Option<bmux_attach_pipeline::pointer_shape::ResolvedPointerShape>,
    pub(super) last_pointer_shape:
        Option<bmux_attach_pipeline::pointer_shape::ResolvedPointerShape>,
    pub mouse: AttachMouseState,
    /// Active inline tab rename editor, when a tab label is being edited.
    /// Open tab context menu, when one has been summoned.
    pub visual_projection_updates: Vec<AttachVisualProjectionUpdate>,
    /// Presentation streams this view must start again from a snapshot.
    pub stream_resyncs: super::published_streams::ResyncRequests,
    /// The hello this view's presentation streams were last asked with.
    pub stream_hellos: super::published_streams::StreamHellos,
    pub dirty: AttachDirtyFlags,

    /// Resolved host terminal support for left/right margin mode (`DECLRMM` / `DECSLRM`),
    /// combining startup `DECRQM` probing with the conservative environment heuristic.
    pub host_left_right_margins: Option<bool>,
    // -- Image protocol support (feature-gated) --
    /// Per-pane image cache received from the server.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    pub pane_images: BTreeMap<Uuid, Vec<bmux_attach_image_protocol::AttachPaneImage>>,
    /// Per-pane last-seen image sequence numbers for delta queries.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    pub image_sequences: BTreeMap<Uuid, u64>,
    /// The images each pane shows whose contents are not here yet: what they replace goes on
    /// showing until then.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    pub awaited_images: BTreeMap<Uuid, Vec<super::pane_images::AwaitedImage>>,
    /// Detected host terminal image capabilities.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    pub host_image_caps: bmux_image::HostImageCapabilities,
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    /// Decoded payloads of the pane images frames place.
    pub pane_image_payloads: super::pane_images::PaneImagePayloads,
    /// Image limits from config (read once at attach time); frames are presented with them and
    /// `host_image_caps`.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    pub image_config: bmux_image::ImageConfig,
}

#[derive(Debug, Clone, Default)]
pub struct ClipboardSyncState {
    pub attempt_at: Option<Instant>,
    pub activity_at: Option<Instant>,
    pub payload_hash: Option<String>,
    /// Whether this connection's server has a clipboard of its own on this machine, once it was
    /// asked.
    pub wanted: Option<bool>,
    pub retry_after: Option<Instant>,
    pub consecutive_failures: u32,
    /// The failures the log already warned of.
    pub reported: BTreeSet<String>,
}

/// Decoded local clipboard payload produced by the off-thread reader.
pub(super) struct ClipboardReadPayload {
    pub(super) mime: String,
    pub(super) bytes: Vec<u8>,
    pub(super) text: Option<String>,
    pub(super) source: String,
    pub(super) attempts: String,
}

/// An in-flight local clipboard read running on a blocking worker thread so
/// keystrokes and pointer events are never stalled by external clipboard tools.
pub(super) struct PendingClipboardRead {
    pub(super) trigger_label: &'static str,
    pub(super) started_at: Instant,
    pub(super) sync_config: ClipboardRemoteSyncConfig,
    pub(super) task:
        switchy_async::task::JoinHandle<std::result::Result<Option<ClipboardReadPayload>, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachPointerOwner {
    Plugin,
    Resize,
    Floating,
    Selection,
}

/// The pointer over a surface region that takes keyboard focus by hover.
#[derive(Debug, Clone)]
pub struct HoverFocus {
    /// The surface it is over, and the region.
    pub surface: Uuid,
    pub region: bmux_plugin::surface::PluginSurfaceRegionId,
    /// Since when it has been over this region.
    pub since: Instant,
    /// Hovering gave this surface focus since the pointer entered it.
    pub taken: bool,
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct AttachMouseState {
    pub config: MouseBehaviorConfig,
    pub last_position: Option<(u16, u16)>,
    pub last_event_at: Option<Instant>,
    pub hover_started_at: Option<Instant>,
    pub hovered_pane_id: Option<Uuid>,
    /// The hover-focus region under the pointer, for focus-on-hover.
    pub hover_focus: Option<HoverFocus>,
    /// Most recent left-button press cell and time, used to detect double clicks.
    pub last_click: Option<(u16, u16, Instant)>,
    /// Presses in a pane's text, for double (word) and triple (line) click selection.
    pub pane_clicks: PaneClickCounter,
    pub last_focused_pane_id: Option<Uuid>,
    pub resize_drag: Option<AttachMouseResizeDrag>,
    pub floating_drag: Option<AttachMouseFloatingDrag>,
    pub selection_drag: Option<AttachMouseSelectionDrag>,
    /// The left button's gesture ended before its release: what is left of it is nobody's.
    pub left_gesture_ended: bool,
    pub input_capture: Option<AttachInputHookCapture>,
    pub input_hook_last_dispatched_at: BTreeMap<String, Instant>,
    /// Buttons whose press a pane's program was sent, until their release is.
    pub(super) pane_presses: Vec<PanePress>,
}

/// A button a pane's program was told is down. Its drags and its release go to that program
/// wherever the pointer is by then, so the program never keeps a button held.
#[derive(Debug, Clone, Copy)]
pub(super) struct PanePress {
    pub button: bmux_terminal::event::MouseButton,
    pub session: Uuid,
    pub pane: Uuid,
    /// The last cell of the pane it was told.
    pub cell: (u16, u16),
}

impl AttachMouseState {
    pub(super) fn pane_press_of(
        &self,
        button: bmux_terminal::event::MouseButton,
    ) -> Option<PanePress> {
        self.pane_presses
            .iter()
            .find(|press| press.button == button)
            .copied()
    }

    #[must_use]
    pub(crate) fn pointer_owner(&self) -> Option<AttachPointerOwner> {
        if self
            .input_capture
            .as_ref()
            .is_some_and(|capture| capture.pointer)
        {
            Some(AttachPointerOwner::Plugin)
        } else if self.resize_drag.is_some() {
            Some(AttachPointerOwner::Resize)
        } else if self.floating_drag.is_some() {
            Some(AttachPointerOwner::Floating)
        } else if self.selection_drag.is_some() {
            Some(AttachPointerOwner::Selection)
        } else {
            None
        }
    }

    #[must_use]
    pub(crate) fn pointer_owner_count(&self) -> usize {
        usize::from(
            self.input_capture
                .as_ref()
                .is_some_and(|capture| capture.pointer),
        ) + usize::from(self.resize_drag.is_some())
            + usize::from(self.floating_drag.is_some())
            + usize::from(self.selection_drag.is_some())
    }

    #[must_use]
    pub(crate) fn has_single_pointer_owner(&self) -> bool {
        self.pointer_owner_count() <= 1
    }

    pub(crate) fn clear_plugin_pointer_capture(&mut self) {
        if let Some(capture) = self.input_capture.as_mut() {
            capture.pointer = false;
            if capture.keyboard_keys.is_empty() {
                self.input_capture = None;
            }
        }
    }

    pub(crate) fn clear_pointer_gestures(&mut self) {
        self.clear_plugin_pointer_capture();
        // `last_click` is deliberately preserved: it is click *history* used for
        // double-click detection, not an in-flight gesture. Clearing it here
        // would break double-click, because arming a drag on the first press
        // routes through this function.
        if self.resize_drag.take().is_some() | self.floating_drag.take().is_some() {
            self.left_gesture_ended = true;
        }
        self.end_selection_drag();
        debug_assert!(self.has_single_pointer_owner());
    }

    /// End a selection drag whose button may still be down. Its selection stays as it is.
    pub(crate) const fn end_selection_drag(&mut self) {
        if self.selection_drag.take().is_some() {
            self.left_gesture_ended = true;
        }
    }

    /// Whether `kind` is what is left of a gesture that ended before its release. It must not
    /// reach what is under the pointer, where no button went down.
    pub(crate) fn is_left_of_ended_gesture(
        &mut self,
        kind: bmux_terminal::event::MouseEventKind,
    ) -> bool {
        use bmux_terminal::event::{MouseButton, MouseEventKind};
        match kind {
            MouseEventKind::Drag(MouseButton::Left) => self.left_gesture_ended,
            MouseEventKind::Up(MouseButton::Left) => std::mem::take(&mut self.left_gesture_ended),
            // The button is up, or was until now.
            MouseEventKind::Moved | MouseEventKind::Down(MouseButton::Left) => {
                self.left_gesture_ended = false;
                false
            }
            _ => false,
        }
    }

    pub(crate) fn clear_mutation_pointer_gestures(&mut self) {
        self.resize_drag = None;
        self.floating_drag = None;
        debug_assert!(self.has_single_pointer_owner());
    }

    pub(crate) fn prepare_pointer_owner_acquisition(&mut self) {
        self.clear_pointer_gestures();
        // A new gesture begins.
        self.left_gesture_ended = false;
        debug_assert!(self.pointer_owner().is_none());
    }

    pub(crate) fn debug_assert_single_pointer_owner(&self) {
        debug_assert!(self.has_single_pointer_owner());
    }

    pub(crate) fn normalize_pointer_owner(&mut self) -> Option<AttachPointerOwner> {
        let owner = self.pointer_owner();
        if self.has_single_pointer_owner() {
            return owner;
        }

        match owner {
            Some(AttachPointerOwner::Plugin) => {
                self.resize_drag = None;
                self.floating_drag = None;
                self.selection_drag = None;
            }
            Some(AttachPointerOwner::Resize) => {
                self.floating_drag = None;
                self.selection_drag = None;
            }
            Some(AttachPointerOwner::Floating) => {
                self.selection_drag = None;
            }
            Some(AttachPointerOwner::Selection) | None => {}
        }
        debug_assert!(self.has_single_pointer_owner());
        owner
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachInputHookCapture {
    pub hook: AttachInputHook,
    pub pointer: bool,
    pub keyboard_keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachUiReduction {
    pub consumed: bool,
    pub effects: Vec<AttachUiEffect>,
}

impl AttachUiReduction {
    pub const fn ignored() -> Self {
        Self {
            consumed: false,
            effects: Vec::new(),
        }
    }

    pub const fn consumed() -> Self {
        Self {
            consumed: true,
            effects: Vec::new(),
        }
    }

    pub fn with_effect(effect: AttachUiEffect) -> Self {
        Self {
            consumed: true,
            effects: vec![effect],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachUiEffect {
    Resize {
        pane_id: Uuid,
        direction: PaneResizeDirection,
        cells: u16,
    },
    Focus {
        pane_id: Uuid,
    },
    MoveFloating {
        pane_id: Uuid,
        x: u16,
        y: u16,
    },
    /// Only the axes that change: the other keeps its place and its size.
    ResizeFloating {
        pane_id: Uuid,
        /// The left column and the width.
        horizontal: Option<(u16, u16)>,
        /// The top row and the height.
        vertical: Option<(u16, u16)>,
    },
}

/// The edges of a floating pane that a drag moves. Without one it moves the pane.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FloatingEdges {
    pub left: bool,
    pub right: bool,
    pub bottom: bool,
}

impl FloatingEdges {
    pub const fn any(self) -> bool {
        self.left || self.right || self.bottom
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachMouseFloatingDrag {
    pub pane_id: Uuid,
    pub edges: FloatingEdges,
    /// The pane when the drag began, and as last asked for.
    pub start: bmux_attach_layout_protocol::AttachRect,
    pub last: bmux_attach_layout_protocol::AttachRect,
    /// What the tiled panes cover.
    pub area: bmux_attach_layout_protocol::AttachRect,
    pub start_column: u16,
    pub start_row: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachMouseSelectionDrag {
    pub pane_id: Uuid,
    pub anchor: AttachScrollbackPosition,
    pub active: bool,
    /// The pointer is past an edge of the pane, which scrolls it.
    pub scroll: Option<AttachSelectionScroll>,
}

/// Scrolling under a selection dragged past the pane's top or bottom edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachSelectionScroll {
    /// Rows per step: up when negative.
    pub rows: isize,
    pub due: Instant,
}

/// A copy of `pane`'s selection that waits for the view to be scrolled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeferredCopy {
    pub pane: Uuid,
    pub(super) destination: super::history_copy::Destination,
    pub exit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachMouseResizeDrag {
    pub horizontal: Option<AttachMouseResizeAxisDrag>,
    pub vertical: Option<AttachMouseResizeAxisDrag>,
    pub last_column: u16,
    pub last_row: u16,
    pub latest_column: u16,
    pub latest_row: u16,
    pub last_applied_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachMouseResizeAxisDrag {
    pub positive_target_pane_id: Uuid,
    pub positive_direction: PaneResizeDirection,
    pub negative_target_pane_id: Uuid,
    pub negative_direction: PaneResizeDirection,
}

/// Minimum interval between applied window resizes during a continuous resize
/// burst (~60 Hz). An isolated resize applies immediately with zero added
/// latency; subsequent resizes within the cadence window coalesce to the latest
/// geometry and flush on the trailing edge.
pub const ATTACH_RESIZE_BURST_CADENCE: Duration = Duration::from_millis(16);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingAttachResize {
    pub cols: u16,
    pub rows: u16,
    pub geometry: super::input::TerminalGeometry,
    pub received_at: Instant,
}

#[derive(Debug, Clone)]
pub struct AttachResizePacer {
    cadence: Duration,
    last_applied_at: Option<Instant>,
    pending: Option<PendingAttachResize>,
}

impl AttachResizePacer {
    #[must_use]
    pub const fn new(cadence: Duration) -> Self {
        Self {
            cadence,
            last_applied_at: None,
            pending: None,
        }
    }

    /// Record an incoming resize event at `now`.
    ///
    /// Returns `Some(resize)` immediately when no cadence window is active
    /// (first resize or after at least `cadence` has elapsed since the last
    /// applied resize), guaranteeing zero added latency for isolated resizes.
    /// Otherwise coalesces into the pending slot (keeping only the latest
    /// geometry) and returns `None` until [`Self::flush_if_due`] or
    /// [`Self::flush_now`] drains it.
    pub fn record_resize(
        &mut self,
        cols: u16,
        rows: u16,
        geometry: super::input::TerminalGeometry,
        now: Instant,
    ) -> Option<PendingAttachResize> {
        let resize = PendingAttachResize {
            cols,
            rows,
            geometry,
            received_at: now,
        };
        let due = self.cadence.is_zero()
            || self
                .last_applied_at
                .is_none_or(|last| now.saturating_duration_since(last) >= self.cadence);
        if due {
            self.pending = None;
            self.last_applied_at = Some(now);
            Some(resize)
        } else {
            self.pending = Some(resize);
            None
        }
    }

    /// Deadline when a pending coalesced resize should flush, or `None` when
    /// idle (no pending resize).
    #[must_use]
    pub fn next_flush_deadline(&self) -> Option<Instant> {
        let pending = self.pending.as_ref()?;
        Some(
            self.last_applied_at
                .map_or(pending.received_at, |last| last + self.cadence),
        )
    }

    #[must_use]
    pub const fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Flush the pending resize if the cadence window has elapsed by `now`.
    pub fn flush_if_due(&mut self, now: Instant) -> Option<PendingAttachResize> {
        let deadline = self.next_flush_deadline()?;
        if now < deadline {
            return None;
        }
        self.flush_now(now)
    }

    /// Immediately flush any pending resize (e.g., before processing
    /// non-resize input that depends on current viewport geometry).
    pub fn flush_now(&mut self, now: Instant) -> Option<PendingAttachResize> {
        let pending = self.pending.take()?;
        self.last_applied_at = Some(now);
        Some(pending)
    }

    /// Discard any pending resize (e.g., on native viewport suspend).
    pub const fn clear(&mut self) {
        self.pending = None;
    }
}

impl AttachViewState {
    /// Whether what is typed now is meant for what an answered prompt brings, which is not there
    /// yet. A further prompt of whoever asked is.
    pub(super) const fn answer_holds_input(&self) -> bool {
        self.answer_hold.holds() && !self.prompt.is_active()
    }

    /// Whether help is open.
    #[must_use]
    pub fn help_open(&self) -> bool {
        self.host_views.help_open()
    }

    /// Open or close help: it takes the keyboard while it is open.
    pub fn set_help_open(&mut self, open: bool) {
        let resources = bmux_plugin::AttachPresentationResources {
            layouts: self.presentation_layouts.clone(),
            allocations: self.presentation_allocations.clone(),
            surfaces: self.presentation_surfaces.clone(),
            input: self.presentation_input.clone(),
            events: self.presentation_events.clone(),
        };
        self.host_views.set_help_open(open, &resources);
        if open {
            self.mouse.clear_pointer_gestures();
        }
        self.dirty
            .mark_retained_surfaces_dirty(AttachDirtySource::HelpOverlay);
        self.dirty
            .mark_overlay_dirty(AttachDirtySource::HelpOverlay);
    }

    /// Bind the explicitly authorized observer to this view, never a global registry.
    pub fn set_observer(&mut self, publisher: super::observer::AttachObserverPublisher) {
        self.pane_zoom
            .shared
            .clone_from(&publisher.pane_zoom_shared);
        self.observer = Some(publisher);
        self.apply_observer_picture_capabilities();
        self.dirty.mark_full_frame(AttachDirtySource::ManualRedraw);
    }

    /// Prepare frames for what the observer's presenter declared it draws besides cells
    /// (cells only without an observer). A change makes the next frame full.
    pub(super) fn apply_observer_picture_capabilities(&mut self) {
        let capabilities = self.observer.as_ref().map_or(
            bmux_tui::native_picture::PictureCapabilities::CELLS_ONLY,
            super::observer::AttachObserverPublisher::picture_capabilities,
        );
        self.presentation.set_picture_capabilities(capabilities);
    }

    /// Start with independently owned retained presentation resources.
    pub fn with_private_presentation(attach_info: bmux_client::AttachOpenInfo) -> Self {
        let mut state = Self::new(attach_info);
        state.presentation_events = std::sync::Arc::new(bmux_plugin::EventBus::new());
        state.presentation_extensions =
            std::sync::Arc::new(bmux_plugin::RenderExtensionRegistry::new());
        state.presentation_layouts =
            std::sync::Arc::new(bmux_plugin::layout::PluginLayoutRegistry::new(64));
        state.presentation_allocations =
            std::sync::Arc::new(bmux_plugin::layout::AllocationRegistry::default());
        state.presentation_surfaces =
            std::sync::Arc::new(bmux_plugin::surface::PluginSurfaceRegistry::new(64));
        state.presentation_input =
            std::sync::Arc::new(bmux_plugin::AttachPresentationInputRegistry::new());
        state
    }
    // Keep explicit defaults together: this constructor is the audit point for
    // per-view resource isolation, not orchestration to split apart.
    #[allow(clippy::too_many_lines)]
    pub fn new(attach_info: bmux_client::AttachOpenInfo) -> Self {
        Self {
            link: AttachLinkHealth::default(),
            stream_gone: false,
            pointer_grid_available: None,
            post_hydration_layout_sync_pending: false,
            retarget_settled_view_change: None,
            catalog_needs_refresh: false,
            catalog_needs_reconcile: false,
            cached_input_hooks: None,
            output_push: OutputPush::default(),
            background_repaint_pacer: BackgroundRepaintPacer::default(),
            producer_barriers_changed: false,
            clipboard_permissions: std::collections::BTreeMap::new(),
            clipboard_osc52_policy: bmux_config::ClipboardOsc52Policy::default(),
            config: super::live_config::fixed(bmux_config::BmuxConfig::default()),
            refused_settings: BTreeMap::new(),
            selected_profile: None,
            terminal_copies: super::terminal_copy::TerminalCopies::default(),
            replay_log: super::replay_log::ReplayLog::from_env(),
            presenting: false,
            terminal_presenter: bmux_attach_pipeline::frame_presenter::FramePresenter::new(),
            terminal_colors: bmux_appearance::RuntimeTerminalColors::default(),
            host_colors: bmux_tui::capabilities::TerminalColorReport::default(),
            retained_extensions:
                bmux_attach_pipeline::retained_extensions::RetainedExtensions::default(),
            prepared_extensions: None,
            presentation_only: false,
            allow_retarget: true,
            viewport_guard: None,
            client_label: None,
            terminal_focused: true,
            view_visibility: super::view_visibility::ViewVisibility::default(),
            viewport_ownership: None,
            viewport_ownership_unsupported: false,
            presentation: bmux_tui::presentation::PresentationState::new(
                bmux_tui::geometry::Rect::new(0, 0, 0, 0),
            ),
            observer: None,
            projection_cache: super::observer::ProjectionCache::default(),
            async_services: None,
            committed_source: None,
            observation_only: false,
            local_transport: false,
            keeps_clipboard: false,
            read_only: false,
            decoration_lifetime: Uuid::new_v4(),
            decoration_layout_revision: 0,
            plain_borders: false,
            presentation_events: std::sync::Arc::new(bmux_plugin::EventBus::new()),
            attach_alerts: None,
            presentation_extensions: std::sync::Arc::new(
                bmux_plugin::RenderExtensionRegistry::new(),
            ),
            pane_scenes: None,
            decoration_layers: None,
            host_views: super::host_views::HostViews::default(),
            presentation_layouts: std::sync::Arc::new(
                bmux_plugin::layout::PluginLayoutRegistry::new(PRESENTATION_OWNER_CONTRIBUTIONS),
            ),
            presentation_allocations: std::sync::Arc::default(),
            presentation_surfaces: std::sync::Arc::new(
                bmux_plugin::surface::PluginSurfaceRegistry::new(PRESENTATION_OWNER_CONTRIBUTIONS),
            ),
            presentation_input: std::sync::Arc::new(
                bmux_plugin::AttachPresentationInputRegistry::new(),
            ),
            self_client_id: None,
            command_state: None,
            owned_frontends: None,
            attached_id: attach_info.session_id,
            attached_context_id: attach_info.context_id,
            can_write: attach_info.can_write,
            input_suspended: false,
            outer_paste_capture_enabled: false,
            ui_mode: AttachUiMode::Normal,
            local_presentation: None,
            last_local_presentation_fingerprint: None,
            last_local_rows_fingerprint: None,
            profile_revision: 0,
            #[cfg(test)]
            local_presentation_rebuilds: 0,
            #[cfg(test)]
            local_rows_rebuilds: 0,
            #[cfg(test)]
            content_only_fast_path_renders: 0,
            active_mode_id: "normal".to_string(),
            scroll_exit_key: None,
            input_kept_status: None,
            captured_alternate: BTreeSet::new(),
            pane_scrollback: PaneScrollbackViews::new(),
            departed_scrollback: std::collections::BTreeMap::new(),
            decoded_history: std::collections::BTreeMap::new(),
            scroll_started: std::collections::BTreeMap::new(),
            scroll_boundary: std::collections::BTreeMap::new(),
            pending_scroll: std::collections::BTreeMap::new(),
            history_prefetch: std::collections::VecDeque::new(),
            history_images_due: std::collections::BTreeSet::new(),
            #[cfg(any(
                feature = "image-sixel",
                feature = "image-kitty",
                feature = "image-iterm2"
            ))]
            held_images: super::held_images::HeldImages::default(),
            scrollback_fetch: None,
            scrollback_cache: super::scrollback_cache::ScrollbackCache::default(),
            history_copies: Vec::new(),
            deferred_copy: None,
            search: None,
            last_search: None,
            word_moves: None,
            scrollback_replay_pending: false,
            left_scrollback_pins: Vec::new(),
            prompt: AttachPromptState::default(),
            answer_hold: super::prompt_ui::AnswerHold::default(),
            transient_status: None,
            transient_status_until: None,
            published_status: None,
            transient_status_ttl: None,
            control_catalog_revision: 0,
            cached_tab_list: None,
            cached_contexts: Vec::new(),
            cached_sessions: Vec::new(),
            cached_context_session_bindings: Vec::new(),
            image_execution_incarnations: BTreeMap::new(),
            driver_geometry: None,
            pane_zoom: super::pane_zoom_native::PaneZoomState::default(),
            output_features: None,
            pane_buffers: BTreeMap::new(),
            scoped_pane_appearances: BTreeMap::new(),
            terminal_graphics_cache: TerminalGraphicsCache::new(),
            clipboard_remote_sync: ClipboardRemoteSyncConfig::default(),
            clipboard_sync_state: ClipboardSyncState::default(),
            pending_clipboard_read: None,
            clipboard_work: super::native_clipboard::ClipboardWork::default(),
            pane_transfers: super::pane_transfers::PaneTransfers::default(),
            pane_mouse_protocol_hints: BTreeMap::new(),
            pane_input_mode_hints: BTreeMap::new(),
            cached_layout_state: None,
            pointer_layout: None,
            pointer_admission: super::pointer_admission::PointerAdmission::default(),
            last_attach_view_revision: None,
            retained_compositor: RetainedCompositor::new(),
            retained_plugin_surface_ids: BTreeSet::new(),
            embeds: Vec::new(),
            embed_focus: None,
            terminal_outputs: super::terminal_outputs::TerminalOutputs::default(),
            plugin_lowering: switchy_thread::sync::Mutex::default(),
            clicks: ClickCounter::default(),
            theme: bmux_presentation_scene::ThemeColors::default(),
            plugin_pointer_router: Box::default(),
            plugin_focus: RetainedFocusState::default(),
            panes_look_unfocused: false,
            notified_plugin_focus: None,
            opaque_overlay_rects: Vec::new(),
            last_help_overlay_surface: None,
            last_prompt_overlay_surface: None,
            last_cursor_state: None,
            last_presented_geometry: None,
            last_fast_path_meta: None,
            pointer_shape: None,
            last_pointer_shape: None,
            mouse: AttachMouseState {
                config: MouseBehaviorConfig::default(),
                ..AttachMouseState::default()
            },
            visual_projection_updates: Vec::new(),
            stream_resyncs: std::sync::Arc::default(),
            stream_hellos: super::published_streams::StreamHellos::default(),
            dirty: AttachDirtyFlags::default(),
            host_left_right_margins: None,
            #[cfg(any(
                feature = "image-sixel",
                feature = "image-kitty",
                feature = "image-iterm2"
            ))]
            awaited_images: BTreeMap::new(),
            #[cfg(any(
                feature = "image-sixel",
                feature = "image-kitty",
                feature = "image-iterm2"
            ))]
            pane_images: BTreeMap::new(),
            #[cfg(any(
                feature = "image-sixel",
                feature = "image-kitty",
                feature = "image-iterm2"
            ))]
            image_sequences: BTreeMap::new(),
            #[cfg(any(
                feature = "image-sixel",
                feature = "image-kitty",
                feature = "image-iterm2"
            ))]
            host_image_caps: bmux_image::HostImageCapabilities::default(),
            #[cfg(any(
                feature = "image-sixel",
                feature = "image-kitty",
                feature = "image-iterm2"
            ))]
            pane_image_payloads: super::pane_images::PaneImagePayloads::default(),
            #[cfg(any(
                feature = "image-sixel",
                feature = "image-kitty",
                feature = "image-iterm2"
            ))]
            image_config: bmux_image::ImageConfig::default(),
        }
    }

    #[must_use]
    pub fn runtime_appearance_for_pane<'a>(
        &'a self,
        pane_id: &Uuid,
        fallback: &'a RuntimeAppearance,
    ) -> &'a RuntimeAppearance {
        self.scoped_pane_appearances
            .get(pane_id)
            .unwrap_or(fallback)
    }

    pub fn set_transient_status(
        &mut self,
        message: impl Into<String>,
        _now: Instant,
        ttl: Duration,
    ) {
        // Status text may be a host's (an error it returned): never let it
        // reach the terminal as control sequences.
        let message = message.into();
        self.transient_status = Some(match bmux_cli_output::printable_line(&message) {
            std::borrow::Cow::Borrowed(_) => message,
            std::borrow::Cow::Owned(clean) => clean,
        });
        self.transient_status_until = None;
        self.transient_status_ttl = Some(ttl);
    }

    /// A frame presented the current status: start its display time.
    pub fn transient_status_presented(&mut self, now: Instant) {
        if self.transient_status.is_some()
            && self.transient_status_until.is_none()
            && let Some(ttl) = self.transient_status_ttl
        {
            self.transient_status_until = Some(now + ttl);
        }
    }

    /// A frame was drawn. A status set after its rows were published is not on it: that one's
    /// display time starts with the next frame.
    pub(super) fn frame_presented(&mut self, now: Instant) {
        if self.transient_status == self.published_status {
            self.transient_status_presented(now);
        }
    }

    pub fn clear_expired_transient_status(&mut self, now: Instant) -> bool {
        let Some(until) = self.transient_status_until else {
            return false;
        };
        if now < until {
            return false;
        }
        self.transient_status = None;
        self.transient_status_until = None;
        self.transient_status_ttl = None;
        true
    }

    /// Pane that keyboard scrollback actions apply to.
    #[must_use]
    pub fn focused_pane_id(&self) -> Option<Uuid> {
        Some(self.cached_layout_state.as_ref()?.focused_pane_id)
    }

    /// Scrollback view for one specific pane, if that pane is in scrollback.
    #[must_use]
    pub fn scrollback_for(&self, pane_id: Uuid) -> Option<PaneScrollbackView> {
        self.pane_scrollback.get(&pane_id).copied()
    }

    pub fn scrollback_for_mut(&mut self, pane_id: Uuid) -> Option<&mut PaneScrollbackView> {
        self.pane_scrollback.get_mut(&pane_id)
    }

    /// Whether one specific pane is in scrollback.
    #[must_use]
    pub fn scrollback_active_for(&self, pane_id: Uuid) -> bool {
        self.pane_scrollback.contains_key(&pane_id)
    }

    /// Scrollback view of the focused pane, if any.
    #[must_use]
    pub fn focused_scrollback(&self) -> Option<PaneScrollbackView> {
        self.scrollback_for(self.focused_pane_id()?)
    }

    pub fn focused_scrollback_mut(&mut self) -> Option<&mut PaneScrollbackView> {
        let pane_id = self.focused_pane_id()?;
        self.scrollback_for_mut(pane_id)
    }

    /// Forget the live images of `pane`, those on their way among them.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    pub(super) fn forget_images(&mut self, pane: Uuid) {
        self.pane_images.remove(&pane);
        self.image_sequences.remove(&pane);
        self.awaited_images.remove(&pane);
    }

    /// Live images must never be projected over captured historical text.
    /// Historical graphics need their own capture-bound viewport projection;
    /// absence of that projection is not permission to substitute live images.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    #[must_use]
    pub fn presented_images(
        &self,
        pane_id: Uuid,
    ) -> &[bmux_attach_image_protocol::AttachPaneImage] {
        if self.scrollback_active_for(pane_id) {
            return self
                .pane_buffers
                .get(&pane_id)
                .and_then(|buffer| buffer.scrollback_window.as_ref())
                .map_or(&[], |window| window.images.as_slice());
        }
        self.pane_images.get(&pane_id).map_or(&[], Vec::as_slice)
    }

    /// Whether the selected presentation contains graphics, including immutable
    /// history windows after live image deletion. Used for raster damage repair.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    #[must_use]
    pub fn has_presented_images(&self) -> bool {
        self.pane_images
            .keys()
            .chain(self.pane_buffers.keys())
            .any(|pane| !self.presented_images(*pane).is_empty())
    }

    /// Whether the last frame presented left any image showing (on the host, and for
    /// observers).
    #[must_use]
    #[cfg_attr(
        not(all(
            test,
            feature = "playbook-host",
            any(
                feature = "image-sixel",
                feature = "image-kitty",
                feature = "image-iterm2"
            )
        )),
        allow(dead_code, reason = "observed only by playbook image test assertions")
    )]
    pub fn shows_images(&self) -> bool {
        self.terminal_presenter.shows_images()
    }

    /// Whether graphics are, or were last frame, on the host terminal: pane rows must then not
    /// be moved there, since moving them would move or orphan the graphics.
    #[must_use]
    #[allow(
        dead_code,
        reason = "preserved alongside per-rect host_graphic_rects for callers needing a global check"
    )]
    #[cfg_attr(
        not(any(
            feature = "image-sixel",
            feature = "image-kitty",
            feature = "image-iterm2"
        )),
        expect(
            clippy::unused_self,
            clippy::missing_const_for_fn,
            reason = "graphics exist only with an image protocol"
        )
    )]
    pub fn graphics_on_host(&self) -> bool {
        #[cfg(any(
            feature = "image-sixel",
            feature = "image-kitty",
            feature = "image-iterm2"
        ))]
        {
            self.has_presented_images() || self.shows_images()
        }
        #[cfg(not(any(
            feature = "image-sixel",
            feature = "image-kitty",
            feature = "image-iterm2"
        )))]
        {
            false
        }
    }

    /// Screen rects occupied by graphics that are, or were last frame, on the host terminal.
    ///
    /// Includes committed placements in the presenter's image scene, cached extension graphic
    /// overlays, and inline pane images about to be presented for visible surfaces in `scene`.
    /// Moving rows inside any of these rects on the host terminal would move or orphan the
    /// graphics; panes whose content does not intersect any returned rect may still use hardware
    /// scroll regions.
    #[must_use]
    #[cfg_attr(
        not(any(
            feature = "image-sixel",
            feature = "image-kitty",
            feature = "image-iterm2"
        )),
        expect(
            clippy::unused_self,
            clippy::missing_const_for_fn,
            reason = "graphics exist only with an image protocol"
        )
    )]
    pub fn host_graphic_rects(&self, scene: &AttachScene) -> Vec<DamageRect> {
        #[cfg(any(
            feature = "image-sixel",
            feature = "image-kitty",
            feature = "image-iterm2"
        ))]
        {
            let mut rects = Vec::new();
            for placement in self.terminal_presenter.image_scene().placements() {
                let rect = placement.clip.intersection(placement.destination);
                if rect.width > 0 && rect.height > 0 {
                    rects.push(DamageRect::new(rect.x, rect.y, rect.width, rect.height));
                }
            }
            for entry in self.terminal_graphics_cache.values() {
                let rect = entry.placement.cell_rect;
                if rect.w > 0 && rect.h > 0 {
                    rects.push(DamageRect::new(rect.x, rect.y, rect.w, rect.h));
                }
            }
            for surface in &scene.surfaces {
                let Some(pane) = surface.pane_id else {
                    continue;
                };
                if !surface.visible {
                    continue;
                }
                let content = bmux_tui::geometry::Rect::new(
                    surface.content_rect.x,
                    surface.content_rect.y,
                    surface.content_rect.w,
                    surface.content_rect.h,
                );
                for image in self.presented_images(pane) {
                    let destination = bmux_tui::geometry::Rect::new(
                        content.x.saturating_add(image.position_col),
                        content.y.saturating_add(image.position_row),
                        image.cell_cols,
                        image.cell_rows,
                    );
                    let clipped = destination.intersection(content);
                    if clipped.width > 0 && clipped.height > 0 {
                        rects.push(DamageRect::new(
                            clipped.x,
                            clipped.y,
                            clipped.width,
                            clipped.height,
                        ));
                    }
                }
            }
            rects
        }
        #[cfg(not(any(
            feature = "image-sixel",
            feature = "image-kitty",
            feature = "image-iterm2"
        )))]
        {
            let _ = scene;
            Vec::new()
        }
    }

    /// Whether the *focused* pane is in scrollback.
    ///
    /// This derives the UI-level "scroll mode" from the focused pane rather
    /// than storing it globally, so focusing a pane that is not scrolled back
    /// reports `false` without any explicit focus-change bookkeeping.
    #[must_use]
    pub fn scrollback_active(&self) -> bool {
        self.focused_pane_id()
            .is_some_and(|pane_id| self.scrollback_active_for(pane_id))
    }

    /// Whether keys, pastes and clicks for one specific pane are kept from its program: its live
    /// screen is out of sight, or was left for scroll mode. A view that only the mouse opened, to
    /// select or by a wheel that found no history, still shows the live screen: input goes to it.
    /// Once a key worked in a view that was scrolled back, it is scroll mode until it is left.
    #[must_use]
    pub fn holds_input_for(&self, pane_id: Uuid) -> bool {
        self.scrollback_for(pane_id).is_some_and(|view| {
            !(view.opened_by_mouse && self.requested_scroll_offset(pane_id) == Some(0))
        })
    }

    /// Whether the *focused* pane is in scroll mode: its keys scroll, and its input is held.
    #[must_use]
    pub fn holds_input(&self) -> bool {
        self.focused_pane_id()
            .is_some_and(|pane_id| self.holds_input_for(pane_id))
    }

    /// Before an action works in the focused view: if that is in scroll mode, it stays so until
    /// it is left, also back at the live end of a view the mouse opened.
    pub(super) fn keep_scroll_mode(&mut self) {
        if self.holds_input()
            && let Some(view) = self.focused_scrollback_mut()
        {
            view.opened_by_mouse = false;
        }
    }

    /// What of the focused pane's scrollback the frame around the panes shows.
    pub(super) fn scroll_presentation(&self) -> ScrollPresentation {
        ScrollPresentation {
            viewed: self.scrollback_active(),
            holds_input: self.holds_input(),
        }
    }

    /// Stop saying that input is kept from the pane once it no longer is.
    pub(super) fn retire_input_kept_status(&mut self) {
        if self.input_kept_status.is_some() && !self.holds_input() {
            let kept = self.input_kept_status.take();
            if self.transient_status == kept {
                self.transient_status = None;
                self.transient_status_until = None;
                self.transient_status_ttl = None;
            }
        }
    }

    /// Reserve conservative worker headroom inside a 256 MiB attachment ceiling.
    /// Charge other replicas and evict derived data, never authoritative history.
    pub(super) fn history_cache_for(
        &mut self,
        pane: Uuid,
    ) -> std::sync::Arc<switchy_async::sync::Mutex<crate::pane_runtime_client::CapturedHistoryCache>>
    {
        const RESIDENT_ALLOWANCE: usize = 96 * 1024 * 1024;
        let mut charges = self
            .decoded_history
            .iter()
            .filter(|(id, _)| **id != pane)
            .map(|(id, cache)| {
                (
                    *id,
                    cache
                        .try_lock()
                        .map_or(RESIDENT_ALLOWANCE, |cache| cache.retained_charge()),
                )
            })
            .collect::<Vec<_>>();
        // Prefer preserving the focused pane, then small replicas. The remaining
        // headroom covers the active replica, worker replacements, and windows.
        let focused = self.focused_pane_id();
        charges.sort_by_key(|(id, bytes)| (Some(*id) == focused, std::cmp::Reverse(*bytes)));
        let mut total = charges
            .iter()
            .fold(0_usize, |sum, (_, bytes)| sum.saturating_add(*bytes));
        for (id, bytes) in charges {
            if total <= RESIDENT_ALLOWANCE && self.decoded_history.len() < 64 {
                break;
            }
            self.decoded_history.remove(&id);
            total = total.saturating_sub(bytes);
        }
        let cache = self.decoded_history.entry(pane).or_default().clone();
        #[cfg(any(
            feature = "image-sixel",
            feature = "image-kitty",
            feature = "image-iterm2"
        ))]
        if let Ok(mut cache) = cache.try_lock() {
            cache.hold_images(&self.held_images);
        }
        cache
    }

    /// Navigation intent is separate from the coherent displayed viewport.
    pub fn requested_scroll_offset(&self, pane: Uuid) -> Option<usize> {
        self.scrollback_for(pane).map(|view| {
            self.pending_scroll
                .get(&pane)
                .copied()
                .unwrap_or(view.offset)
        })
    }

    pub fn request_scroll_offset(&mut self, pane: Uuid, offset: usize) {
        self.scroll_boundary.remove(&pane);
        if self.scrollback_active_for(pane) {
            if self.requested_scroll_offset(pane) != Some(offset) {
                let now = switchy_time::instant_now();
                self.scroll_started
                    .entry(pane)
                    .and_modify(|(_, latest)| *latest = now)
                    .or_insert((now, now));
            }
            if self
                .scrollback_for(pane)
                .is_some_and(|view| view.offset == offset)
            {
                // Already there: nothing will be read that would settle this. A read under way
                // for another offset no longer matches the view, and is dropped when it ends.
                self.pending_scroll.remove(&pane);
            } else {
                self.pending_scroll.insert(pane, offset);
            }
        }
    }

    pub fn exit_scrollback_for(&mut self, pane_id: Uuid) -> bool {
        self.captured_alternate.remove(&pane_id);
        self.decoded_history.remove(&pane_id);
        self.history_prefetch
            .retain(|request| request.pane != pane_id);
        self.scroll_boundary.remove(&pane_id);
        self.scroll_started.remove(&pane_id);
        self.pending_scroll.remove(&pane_id);
        self.scrollback_cache.invalidate(pane_id);
        if let Some(buffer) = self.pane_buffers.get_mut(&pane_id) {
            buffer.retained_screen_copy = false;
            buffer.scrollback_window = None;
        }
        if self
            .scrollback_fetch
            .as_ref()
            .is_some_and(|fetch| fetch.request.pane == pane_id)
        {
            self.scrollback_fetch = None;
        }
        let Some(view) = self.pane_scrollback.remove(&pane_id) else {
            return false;
        };
        self.left_scrollback_pins
            .extend(view.pin.map(|pin| (pane_id, pin)));
        true
    }

    /// Leave every scrollback view. Detaching from a session frees its captures; within one,
    /// the server must be told.
    pub fn leave_all_scrollback(&mut self, session_changed: bool) {
        self.departed_scrollback.clear();
        let left = std::mem::take(&mut self.pane_scrollback);
        if !session_changed {
            self.left_scrollback_pins.extend(
                left.into_iter()
                    .filter_map(|(pane_id, view)| view.pin.map(|pin| (pane_id, pin))),
            );
        }
    }

    /// Leave scrollback for the focused pane only.
    pub fn exit_focused_scrollback(&mut self) -> bool {
        self.focused_pane_id()
            .is_some_and(|pane_id| self.exit_scrollback_for(pane_id))
    }

    /// Go on to a session with the panes `active_pane_ids`: of the scrollback views only those
    /// of panes that moved there stay.
    pub fn take_scrollback_along(&mut self, active_pane_ids: &BTreeSet<Uuid>) {
        self.retain_scrollback_panes(active_pane_ids);
        self.departed_scrollback.clear();
    }

    /// Put aside the scrollback views of panes that are not shown any more, and take up those
    /// of panes that are shown again.
    pub fn retain_scrollback_panes(&mut self, active_pane_ids: &BTreeSet<Uuid>) {
        for (pane, view) in &self.pane_scrollback {
            if !active_pane_ids.contains(pane) {
                let alternate = self.captured_alternate.contains(pane);
                self.departed_scrollback.insert(*pane, (*view, alternate));
            }
        }
        for (pane, (view, alternate)) in self
            .departed_scrollback
            .extract_if(.., |pane, _| active_pane_ids.contains(pane))
        {
            if alternate {
                self.captured_alternate.insert(pane);
            }
            self.pane_scrollback.entry(pane).or_insert(view);
        }
        self.image_execution_incarnations
            .retain(|pane, _| active_pane_ids.contains(pane));
        self.captured_alternate
            .retain(|pane| active_pane_ids.contains(pane));
        self.scroll_started
            .retain(|pane, _| active_pane_ids.contains(pane));
        self.decoded_history
            .retain(|pane, _| active_pane_ids.contains(pane));
        self.pending_scroll
            .retain(|pane, _| active_pane_ids.contains(pane));
        self.pane_scrollback
            .retain(|pane_id, _| active_pane_ids.contains(pane_id));
    }

    /// Whether one specific pane has an active selection.
    #[must_use]
    pub fn selection_active_for(&self, pane_id: Uuid) -> bool {
        self.scrollback_for(pane_id)
            .is_some_and(|view| view.selection_anchor.is_some())
    }

    /// Whether focus-lazy remote clipboard synchronization is enabled according
    /// to the cached attach configuration (zero disk I/O).
    ///
    /// Only a server on this machine that this client may write to receives
    /// the local clipboard: a remote host would otherwise be handed every new
    /// clipboard value (passwords, codes, screenshots), whatever its role.
    #[must_use]
    pub const fn clipboard_remote_sync_focus_lazy_enabled(&self) -> bool {
        self.local_transport
            && !self.keeps_clipboard
            && self.can_write
            && !self.observation_only
            && self.clipboard_remote_sync.enabled
            && matches!(
                self.clipboard_remote_sync.mode,
                ClipboardRemoteSyncMode::FocusLazy
            )
    }

    /// Whether local input activity at `now` crossed the cached idle threshold
    /// and should trigger an asynchronous remote clipboard sync check.
    #[must_use]
    pub fn should_trigger_activity_clipboard_sync(&self, now: Instant) -> bool {
        if !self.clipboard_remote_sync_focus_lazy_enabled() {
            return false;
        }
        self.clipboard_sync_state.activity_at.is_some_and(|last| {
            now.saturating_duration_since(last)
                >= Duration::from_millis(self.clipboard_remote_sync.idle_after_ms)
        })
    }

    /// Whether any local pane zoom projection, request, or zoom selection is active.
    #[must_use]
    pub(super) fn has_active_pane_zoom(&self) -> bool {
        !self.pane_zoom.requested.is_empty()
            || !self.pane_zoom.prepared.is_empty()
            || !self.pane_zoom.committed.is_empty()
            || !self.pane_zoom.prepared_history.is_empty()
            || !self.pane_zoom.committed_history.is_empty()
            || self.pane_zoom.selection.is_some()
            || self.pane_zoom.history_selection.is_some()
    }

    /// Whether the focused pane has an active selection.
    #[must_use]
    pub fn selection_active(&self) -> bool {
        self.focused_scrollback()
            .is_some_and(|view| view.selection_anchor.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_status_display_time_starts_when_presented() {
        let mut state = AttachViewState::new(bmux_client::AttachOpenInfo {
            session_id: Uuid::new_v4(),
            context_id: None,
            can_write: true,
        });
        let set_at = switchy_time::instant_now();
        let ttl = Duration::from_millis(100);
        state.set_transient_status("applied", set_at, ttl);
        // A frame that arrives long after the status was set still shows it.
        let late = set_at + Duration::from_secs(10);
        assert!(!state.clear_expired_transient_status(late));
        state.transient_status_presented(late);
        // Later frames keep the first presentation time.
        state.transient_status_presented(late + ttl);
        assert!(!state.clear_expired_transient_status(late + ttl / 2));
        assert_eq!(state.transient_status.as_deref(), Some("applied"));
        assert!(state.clear_expired_transient_status(late + ttl));
        assert!(state.transient_status.is_none());
        // A replacement owes its own full display time.
        state.set_transient_status("next", late, ttl);
        assert!(!state.clear_expired_transient_status(late + ttl * 3));
    }

    /// Leaving a view by any way hands its capture over to be freed, unless detaching did.
    #[test]
    fn leaving_scrollback_hands_over_its_capture() {
        let mut state = AttachViewState::new(bmux_client::AttachOpenInfo {
            session_id: Uuid::new_v4(),
            context_id: None,
            can_write: true,
        });
        let pane = Uuid::from_u128(1);
        let pin = ScrollbackPin {
            capture: None,
            pin_id: 7,
            total_scrolled_rows: 0,
            max_scrollback_offset: 0,
            stream_end: 0,
            created_epoch_secs: 0,
        };
        let view = PaneScrollbackView {
            offset: 1,
            cursor: AttachScrollbackCursor { row: 0, col: 0 },
            selection_anchor: None,
            selection_shape: bmux_attach_pipeline::SelectionShape::Characters,
            captured_selection: None,
            pin: Some(pin),
            opened_by_mouse: false,
        };
        let mut left = |leave: &dyn Fn(&mut AttachViewState)| {
            state.pane_scrollback.insert(pane, view);
            leave(&mut state);
            assert!(!state.scrollback_active_for(pane));
            std::mem::take(&mut state.left_scrollback_pins)
        };
        let exit = left(&|state| assert!(state.exit_scrollback_for(pane)));
        assert_eq!(exit, [(pane, pin)]);
        assert_eq!(
            left(&|state| state.leave_all_scrollback(false)),
            [(pane, pin)]
        );
        assert_eq!(left(&|state| state.leave_all_scrollback(true)), []);
    }

    /// The selection in a pane that moves to another tab is there when the client shows that
    /// tab next, and gone once the client went elsewhere.
    #[test]
    fn a_scrollback_view_follows_its_pane_to_the_next_session() {
        let (moved, left) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let view = PaneScrollbackView {
            offset: 3,
            cursor: AttachScrollbackCursor { row: 1, col: 4 },
            selection_anchor: Some(AttachScrollbackPosition { line: 7, col: 2 }),
            selection_shape: bmux_attach_pipeline::SelectionShape::Lines,
            captured_selection: None,
            pin: None,
            opened_by_mouse: false,
        };
        let shown = |panes: &[Uuid]| panes.iter().copied().collect::<BTreeSet<_>>();
        // The layout without the pane may arrive before the client goes on, or not.
        for layout_first in [true, false] {
            let mut state = AttachViewState::new(bmux_client::AttachOpenInfo {
                session_id: Uuid::new_v4(),
                context_id: None,
                can_write: true,
            });
            state.pane_scrollback.insert(moved, view);
            state.pane_scrollback.insert(left, view);
            state.captured_alternate.insert(moved);
            if layout_first {
                state.retain_scrollback_panes(&shown(&[left]));
                assert!(!state.scrollback_active_for(moved));
            }
            state.take_scrollback_along(&shown(&[moved, Uuid::from_u128(3)]));
            assert!(state.selection_active_for(moved));
            assert!(state.captured_alternate.contains(&moved));
            assert!(!state.scrollback_active_for(left));

            state.take_scrollback_along(&shown(&[left]));
            state.take_scrollback_along(&shown(&[moved]));
            assert!(!state.scrollback_active_for(moved));
        }
    }

    #[test]
    fn decoded_replicas_are_pane_scoped_and_bounded() {
        let mut state = AttachViewState::new(bmux_client::AttachOpenInfo {
            session_id: Uuid::new_v4(),
            context_id: None,
            can_write: true,
        });
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let first = state.history_cache_for(a);
        let second = state.history_cache_for(b);
        assert!(!std::sync::Arc::ptr_eq(&first, &second));
        assert!(std::sync::Arc::ptr_eq(&first, &state.history_cache_for(a)));
        state.history_cache_for(Uuid::from_u128(3));
        assert_eq!(state.decoded_history.len(), 3);
        state.exit_scrollback_for(b);
        assert!(!state.decoded_history.contains_key(&b));
        state.retain_scrollback_panes(&BTreeSet::new());
        assert!(state.decoded_history.is_empty());
    }

    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    #[test]
    fn historical_text_never_uses_live_images_and_exit_restores_them() {
        let mut state = AttachViewState::new(bmux_client::AttachOpenInfo {
            session_id: Uuid::from_u128(1),
            context_id: None,
            can_write: true,
        });
        let pane = Uuid::from_u128(2);
        let image = bmux_attach_image_protocol::AttachPaneImage {
            id: 1,
            protocol: bmux_attach_image_protocol::AttachImageProtocol::Sixel,
            raw_data: Vec::new().into(),
            compression: bmux_attach_image_protocol::CompressionId::None,
            position_row: 0,
            position_col: 0,
            cell_rows: 1,
            cell_cols: 1,
            pixel_width: 1,
            pixel_height: 1,
        };
        state.pane_images.insert(pane, vec![image]);
        assert_eq!(state.presented_images(pane).len(), 1);
        state.pane_scrollback.insert(
            pane,
            PaneScrollbackView {
                offset: 1,
                cursor: AttachScrollbackCursor { row: 0, col: 0 },
                selection_anchor: None,
                selection_shape: bmux_attach_pipeline::SelectionShape::Characters,
                captured_selection: None,
                pin: None,
                opened_by_mouse: false,
            },
        );
        assert_eq!(state.presented_images(pane), []);
        assert_eq!(state.pane_images[&pane].len(), 1);
        assert!(state.exit_scrollback_for(pane));
        assert_eq!(state.presented_images(pane).len(), 1);
        let historical = state.pane_images.remove(&pane).unwrap();
        state.pane_scrollback.insert(
            pane,
            PaneScrollbackView {
                offset: 1,
                cursor: AttachScrollbackCursor { row: 0, col: 0 },
                selection_anchor: None,
                selection_shape: bmux_attach_pipeline::SelectionShape::Characters,
                captured_selection: None,
                pin: None,
                opened_by_mouse: false,
            },
        );
        state
            .pane_buffers
            .entry(pane)
            .or_default()
            .scrollback_window = Some(bmux_attach_pipeline::PaneScrollbackWindow {
            screen_rows: 0,
            images: historical,
            projection_width: 80,
            row_places: Vec::new(),
            row_anchors: Vec::new(),
            palette: bmux_terminal_grid::StylePalette::default(),
            scrollback_offset: 1,
            max_scrollback_offset: 1,
            total_scrolled_rows: 1,
            rows: Vec::new(),
        });
        assert!(
            state.has_presented_images(),
            "historical-only images need raster repair"
        );
        assert_eq!(state.presented_images(pane).len(), 1);
        state
            .pane_buffers
            .get_mut(&pane)
            .unwrap()
            .scrollback_window
            .as_mut()
            .unwrap()
            .images
            .clear();
        assert!(!state.has_presented_images());
        assert_eq!(state.presented_images(pane), []);
    }

    fn test_floating_drag() -> AttachMouseFloatingDrag {
        let rect = bmux_attach_layout_protocol::AttachRect {
            x: 0,
            y: 0,
            w: 10,
            h: 5,
        };
        AttachMouseFloatingDrag {
            pane_id: Uuid::from_u128(3),
            edges: FloatingEdges::default(),
            start: rect,
            last: rect,
            area: rect,
            start_column: 0,
            start_row: 0,
        }
    }

    fn test_resize_drag() -> AttachMouseResizeDrag {
        AttachMouseResizeDrag {
            horizontal: None,
            vertical: None,
            last_column: 0,
            last_row: 0,
            latest_column: 0,
            latest_row: 0,
            last_applied_at: switchy_time::instant_now(),
        }
    }

    fn test_selection_drag() -> AttachMouseSelectionDrag {
        AttachMouseSelectionDrag {
            pane_id: Uuid::from_u128(4),
            anchor: AttachScrollbackPosition { line: 0, col: 0 },
            scroll: None,
            active: false,
        }
    }

    #[test]
    fn mutation_cancellation_preserves_nonmutation_owners() {
        let mut mouse = AttachMouseState {
            resize_drag: Some(test_resize_drag()),
            floating_drag: Some(test_floating_drag()),
            ..AttachMouseState::default()
        };
        mouse.clear_mutation_pointer_gestures();
        assert_eq!(mouse.pointer_owner(), None);

        mouse.selection_drag = Some(test_selection_drag());
        mouse.clear_mutation_pointer_gestures();
        assert_eq!(mouse.pointer_owner(), Some(AttachPointerOwner::Selection));
    }

    #[test]
    fn pane_scoped_appearance_overrides_fallback_deterministically() {
        let mut state = AttachViewState::new(bmux_client::AttachOpenInfo {
            session_id: Uuid::from_u128(1),
            context_id: None,
            can_write: true,
        });
        let pane_id = Uuid::from_u128(2);
        let fallback = RuntimeAppearance::default();
        let override_appearance = RuntimeAppearance {
            foreground: "#abcdef".to_string(),
            ..RuntimeAppearance::default()
        };

        assert_eq!(
            state
                .runtime_appearance_for_pane(&pane_id, &fallback)
                .foreground,
            fallback.foreground
        );

        state
            .scoped_pane_appearances
            .insert(pane_id, override_appearance.clone());
        assert_eq!(
            state
                .runtime_appearance_for_pane(&pane_id, &fallback)
                .foreground,
            override_appearance.foreground
        );

        state.scoped_pane_appearances.remove(&pane_id);
        assert_eq!(
            state
                .runtime_appearance_for_pane(&pane_id, &fallback)
                .foreground,
            fallback.foreground
        );
    }

    #[test]
    fn dirty_flags_classify_background_pane_output_only_accurately() {
        let focused = Uuid::from_u128(10);
        let background = Uuid::from_u128(20);
        let mut dirty = AttachDirtyFlags::default();
        dirty.clear_frame_damage();
        dirty.layout_needs_refresh = false;

        // Clean state is not background-only.
        assert!(!dirty.is_background_pane_output_only(Some(focused)));
        assert!(!dirty.has_background_pane_output(Some(focused)));

        // Unfocused live PaneOutput only -> background-only.
        dirty.mark_pane_dirty(background, AttachDirtySource::PaneOutput);
        assert!(dirty.is_background_pane_output_only(Some(focused)));
        assert!(dirty.has_background_pane_output(Some(focused)));
        assert!(!dirty.is_background_pane_output_only(None));

        // Adding focused pane output immediately disables background-only pacing.
        dirty.mark_pane_dirty(focused, AttachDirtySource::PaneOutput);
        assert!(!dirty.is_background_pane_output_only(Some(focused)));
        assert!(dirty.has_background_pane_output(Some(focused)));

        // Non-PaneOutput dirty source on an unfocused pane (e.g. Selection, Scrollback)
        // must render immediately.
        dirty.clear_frame_damage();
        dirty.mark_pane_dirty(background, AttachDirtySource::Selection);
        assert!(!dirty.is_background_pane_output_only(Some(focused)));
        assert!(!dirty.has_background_pane_output(Some(focused)));

        // Overlay, layout refresh, full frame, extension, or precise damage must
        // bypass background-only pacing.
        for mutate in [
            |d: &mut AttachDirtyFlags| d.mark_overlay_dirty(AttachDirtySource::PromptOverlay),
            |d: &mut AttachDirtyFlags| {
                d.mark_full_frame(AttachDirtySource::AlternateScreenTransition);
            },
            |d: &mut AttachDirtyFlags| d.mark_layout_refresh(AttachDirtySource::LayoutChanged),
            |d: &mut AttachDirtyFlags| d.mark_extension_dirty(AttachDirtySource::SceneChanged),
            |d: &mut AttachDirtyFlags| {
                d.mark_retained_surfaces_dirty(AttachDirtySource::SceneChanged);
            },
            |d: &mut AttachDirtyFlags| {
                d.mark_surface_changed(Uuid::from_u128(99), AttachDirtySource::SceneChanged);
            },
        ] {
            dirty.clear_frame_damage();
            dirty.layout_needs_refresh = false;
            dirty.mark_pane_dirty(background, AttachDirtySource::PaneOutput);
            assert!(dirty.is_background_pane_output_only(Some(focused)));
            mutate(&mut dirty);
            assert!(!dirty.is_background_pane_output_only(Some(focused)));
        }
    }

    #[test]
    fn background_repaint_pacer_coalesces_floods_and_flushes_promptly() {
        let mut pacer = BackgroundRepaintPacer::default();
        let t0 = switchy_time::instant_now();

        // First background-only update renders immediately without artificial delay.
        assert!(!pacer.should_defer_background_only(t0));
        assert_eq!(pacer.deferred_deadline(), None);
        pacer.record_render(t0, true);

        // Subsequent flood frames within the idle interval (~33ms) are deferred
        // with a bounded flush deadline strictly in the future.
        let t1 = t0 + Duration::from_millis(5);
        assert!(pacer.should_defer_background_only(t1));
        assert_eq!(
            pacer.deferred_deadline(),
            Some(t0 + BACKGROUND_REPAINT_IDLE_INTERVAL)
        );

        let t2 = t0 + Duration::from_millis(20);
        assert!(pacer.should_defer_background_only(t2));
        assert_eq!(
            pacer.deferred_deadline(),
            Some(t0 + BACKGROUND_REPAINT_IDLE_INTERVAL)
        );

        // Once the idle interval elapses, the deferred background frame flushes.
        let t3 = t0 + BACKGROUND_REPAINT_IDLE_INTERVAL;
        assert!(!pacer.should_defer_background_only(t3));
        assert_eq!(pacer.deferred_deadline(), None);
        pacer.record_render(t3, true);
    }

    #[test]
    fn background_repaint_pacer_widens_interval_during_active_local_input() {
        let mut pacer = BackgroundRepaintPacer::default();
        let t0 = switchy_time::instant_now();

        pacer.record_render(t0, true);
        pacer.note_local_input(t0 + Duration::from_millis(10));

        // At +35ms (past the 33ms idle interval, but within the 50ms active-input
        // interval and 150ms active-input window), background-only output is still
        // coalesced to keep typing and navigation responsive.
        let t_during_typing = t0 + Duration::from_millis(35);
        assert_eq!(
            pacer.interval_at(t_during_typing),
            BACKGROUND_REPAINT_ACTIVE_INPUT_INTERVAL
        );
        assert!(pacer.should_defer_background_only(t_during_typing));
        assert_eq!(
            pacer.deferred_deadline(),
            Some(t0 + BACKGROUND_REPAINT_ACTIVE_INPUT_INTERVAL)
        );

        // At +50ms, the bounded deadline elapses and background output flushes.
        let t_flush = t0 + BACKGROUND_REPAINT_ACTIVE_INPUT_INTERVAL;
        assert!(!pacer.should_defer_background_only(t_flush));
        pacer.record_render(t_flush, true);

        // Once the active-input window expires, pacing returns to the idle ~30fps interval.
        let t_after_input = t0 + Duration::from_millis(10) + BACKGROUND_REPAINT_ACTIVE_INPUT_WINDOW;
        assert_eq!(
            pacer.interval_at(t_after_input),
            BACKGROUND_REPAINT_IDLE_INTERVAL
        );
    }

    #[test]
    fn background_repaint_pacer_focused_render_clears_deferred_deadline_and_reset_clears_all() {
        let mut pacer = BackgroundRepaintPacer::default();
        let t0 = switchy_time::instant_now();

        // Initial non-background render (e.g. hydration) does not delay the first
        // background update.
        pacer.record_render(t0, false);
        assert!(!pacer.should_defer_background_only(t0 + Duration::from_millis(1)));

        // After a background render and a deferred flood frame, a focused-pane
        // render that piggybacks background dirtiness clears the deadline and
        // advances the background render timestamp.
        let t1 = t0 + Duration::from_millis(2);
        pacer.record_render(t1, true);
        assert!(pacer.should_defer_background_only(t1 + Duration::from_millis(5)));
        assert!(pacer.deferred_deadline().is_some());

        let t2 = t1 + Duration::from_millis(8);
        pacer.record_render(t2, true);
        assert_eq!(pacer.deferred_deadline(), None);
        assert!(pacer.should_defer_background_only(t2 + Duration::from_millis(10)));

        // Reset (e.g. reconnect) clears all pacing state.
        pacer.reset();
        assert_eq!(pacer.deferred_deadline(), None);
        assert!(!pacer.should_defer_background_only(t2 + Duration::from_millis(11)));
    }

    #[test]
    fn background_repaint_pacer_adapts_intervals_under_heavy_load() {
        let mut pacer = BackgroundRepaintPacer::default();
        let t0 = switchy_time::instant_now();

        assert!(!pacer.is_under_heavy_load(t0));
        assert_eq!(pacer.interval_at(t0), BACKGROUND_REPAINT_IDLE_INTERVAL);

        // Normal fast renders do not trigger load shedding.
        pacer.observe_render_duration(Duration::from_millis(4), t0);
        assert!(!pacer.is_under_heavy_load(t0));
        assert_eq!(pacer.interval_at(t0), BACKGROUND_REPAINT_IDLE_INTERVAL);

        // A slow render (> 16ms) engages heavy-load shedding: idle widens to
        // 100ms and active input widens to 200ms.
        let t1 = t0 + Duration::from_millis(20);
        pacer.observe_render_duration(Duration::from_millis(25), t1);
        assert!(pacer.is_under_heavy_load(t1));
        assert_eq!(
            pacer.interval_at(t1),
            BACKGROUND_REPAINT_HEAVY_LOAD_IDLE_INTERVAL
        );

        pacer.note_local_input(t1);
        assert_eq!(
            pacer.interval_at(t1 + Duration::from_millis(10)),
            BACKGROUND_REPAINT_HEAVY_LOAD_ACTIVE_INPUT_INTERVAL
        );

        // Deferral respects the stretched 200ms deadline under active input + load.
        pacer.record_render(t1, true);
        assert!(pacer.should_defer_background_only(t1 + Duration::from_millis(60)));
        assert_eq!(
            pacer.deferred_deadline(),
            Some(t1 + BACKGROUND_REPAINT_HEAVY_LOAD_ACTIVE_INPUT_INTERVAL)
        );

        // Fast renders decay EWMA, and once the heavy-load window expires
        // pacing returns to baseline intervals.
        for step in 1..=6 {
            pacer.observe_render_duration(
                Duration::from_millis(2),
                t1 + Duration::from_millis(step * 10),
            );
        }
        let t_recovered = t1 + BACKGROUND_REPAINT_HEAVY_LOAD_WINDOW;
        assert!(!pacer.is_under_heavy_load(t_recovered));
        assert_eq!(
            pacer.interval_at(t_recovered),
            BACKGROUND_REPAINT_IDLE_INTERVAL
        );

        // Scheduling lag spikes (> 10ms) also trigger heavy-load shedding.
        let t_lag = t_recovered + Duration::from_millis(50);
        pacer.observe_scheduling_lag(Duration::from_millis(15), t_lag);
        assert!(pacer.is_under_heavy_load(t_lag));
        assert_eq!(
            pacer.interval_at(t_lag),
            BACKGROUND_REPAINT_HEAVY_LOAD_IDLE_INTERVAL
        );

        // Reset clears heavy-load state immediately.
        pacer.reset();
        assert!(!pacer.is_under_heavy_load(t_lag));
        assert_eq!(pacer.interval_at(t_lag), BACKGROUND_REPAINT_IDLE_INTERVAL);
    }

    #[test]
    fn pre_render_input_preemptor_bounds_streak_and_resets_on_render() {
        let mut preemptor = PreRenderInputPreemptor::default();
        for expected in 0..MAX_PRE_RENDER_INPUT_PREEMPTIONS {
            assert_eq!(preemptor.streak(), expected);
            assert!(preemptor.can_preempt());
            preemptor.record_preemption();
        }
        assert_eq!(preemptor.streak(), MAX_PRE_RENDER_INPUT_PREEMPTIONS);
        assert!(
            !preemptor.can_preempt(),
            "must force a render once the consecutive preemption bound is reached"
        );
        preemptor.reset();
        assert_eq!(preemptor.streak(), 0);
        assert!(preemptor.can_preempt());
    }

    #[test]
    fn cached_remote_clipboard_config_gates_activity_sync_without_disk_reads() {
        let mut state = AttachViewState::new(bmux_client::AttachOpenInfo {
            session_id: Uuid::from_u128(1),
            context_id: None,
            can_write: true,
        });
        state.local_transport = true;
        let t0 = switchy_time::instant_now();
        state.clipboard_sync_state.activity_at = Some(t0);

        // Disabled -> never triggers regardless of elapsed idle time.
        state.clipboard_remote_sync.enabled = false;
        assert!(!state.clipboard_remote_sync_focus_lazy_enabled());
        assert!(!state.should_trigger_activity_clipboard_sync(t0 + Duration::from_secs(3600)));

        // Off or Manual -> never triggers on hot input.
        state.clipboard_remote_sync.enabled = true;
        state.clipboard_remote_sync.mode = ClipboardRemoteSyncMode::Off;
        assert!(!state.clipboard_remote_sync_focus_lazy_enabled());
        assert!(!state.should_trigger_activity_clipboard_sync(t0 + Duration::from_secs(3600)));

        state.clipboard_remote_sync.mode = ClipboardRemoteSyncMode::Manual;
        assert!(!state.clipboard_remote_sync_focus_lazy_enabled());
        assert!(!state.should_trigger_activity_clipboard_sync(t0 + Duration::from_secs(3600)));

        // FocusLazy -> triggers strictly once the cached idle_after_ms threshold elapses.
        state.clipboard_remote_sync.mode = ClipboardRemoteSyncMode::FocusLazy;
        state.clipboard_remote_sync.idle_after_ms = 5_000;
        assert!(state.clipboard_remote_sync_focus_lazy_enabled());
        assert!(!state.should_trigger_activity_clipboard_sync(t0 + Duration::from_millis(4_999)));
        assert!(state.should_trigger_activity_clipboard_sync(t0 + Duration::from_millis(5_000)));

        // A remote host, a view-only attachment or an observer never gets the
        // local clipboard, whatever the config says.
        state.local_transport = false;
        assert!(!state.clipboard_remote_sync_focus_lazy_enabled());
        assert!(!state.should_trigger_activity_clipboard_sync(t0 + Duration::from_secs(3600)));
        state.local_transport = true;
        state.keeps_clipboard = true;
        assert!(!state.clipboard_remote_sync_focus_lazy_enabled());
        state.keeps_clipboard = false;
        state.can_write = false;
        assert!(!state.clipboard_remote_sync_focus_lazy_enabled());
        state.can_write = true;
        state.observation_only = true;
        assert!(!state.clipboard_remote_sync_focus_lazy_enabled());
        state.observation_only = false;
        assert!(state.clipboard_remote_sync_focus_lazy_enabled());
    }
}

#[cfg(test)]
mod output_push_tests {
    use super::OutputPush;

    fn frame(pane: u128) -> crate::pane_runtime_client::PaneFrameResult {
        crate::pane_runtime_client::PaneFrameResult {
            pane_id: uuid(pane),
            sync_update_active: false,
            sync_updates_ended: 0,
            encoded: Vec::new(),
            replay_markers: Vec::new(),
            clipboard_writes: Vec::new(),
        }
    }

    const fn uuid(value: u128) -> switchy_uuid::Uuid {
        switchy_uuid::Uuid::from_u128(value)
    }

    #[test]
    fn the_latest_paced_push_is_reported_once_its_frames_are_taken() {
        let mut push = OutputPush::default();
        push.receive_paced(3, 1, vec![frame(1)]);
        push.receive_paced(3, 2, vec![frame(2)]);
        // A push of an earlier stream, still in flight when the client resubscribed.
        push.receive_paced(2, 9, vec![frame(3)]);
        let (frames, report) = push.take_received();
        assert_eq!(frames.len(), 3);
        assert_eq!(report, Some((3, 2)));
        assert_eq!(push.take_received(), (Vec::new(), None));
        // A push outside any stream carries frames but nothing to report.
        push.receive_paced(0, 0, vec![frame(1)]);
        let (frames, report) = push.take_received();
        assert_eq!((frames.len(), report), (1, None));
    }
}
