//! What recordings keep of each session's panes (`pane-runtime-recorded-events-v1`).
//!
//! The manager lock is where every layout, focus and size change happens, so
//! releasing it is where they are noticed: [`SessionRuntimeManager::record_layout_changes`]
//! compares a small stamp of each session with the last one it saw, and only
//! builds a layout when the stamp changed. The layouts are written under the
//! lock, so they keep the order of the changes.

use super::{
    LayoutRect, PaneLayoutNode, PaneSplitDirection, RecordMeta, RecordingEventKind,
    RecordingPayload, SessionRuntimeHandle, SessionRuntimeManager, collect_layout_rects,
    floating_pane_ids, ordered_pane_ids, pane_pty_size, scene_root_from_viewport,
};
use bmux_pane_runtime_plugin_api::pane_runtime_recorded_events_v1::{
    EVENT_KIND, RecordedEvent, RecordedLayout, RecordedNode, RecordedPane, RecordedSize,
    RecordedSplitDirection,
};
use bmux_pane_runtime_state::AttachViewport;
use bmux_session_models::SessionId;
use std::collections::BTreeMap;
use switchy_thread::sync::atomic::Ordering;
use switchy_uuid::Uuid;

/// The size a pane's terminal starts with, before a client sizes its session.
const UNSIZED_PANE: RecordedSize = RecordedSize { cols: 80, rows: 24 };

/// A session's layout can only have changed when this did.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    revision: u64,
    focused: Uuid,
    zoomed: Option<Uuid>,
    viewport: Option<AttachViewport>,
    panes: usize,
}

impl Stamp {
    fn of(runtime: &SessionRuntimeHandle) -> Self {
        Self {
            revision: runtime.attach_view_revision,
            focused: runtime.focused_pane_id,
            zoomed: runtime.zoomed_pane_id,
            viewport: runtime.attach_viewport,
            panes: runtime.panes.len(),
        }
    }
}

struct Seen {
    stamp: Stamp,
    /// The layout recordings hold, if one kept it.
    recorded: Option<RecordedLayout>,
}

/// The state of each session recordings were last told of.
#[derive(Default)]
pub(super) struct RecordedLayouts(BTreeMap<SessionId, Seen>);

const fn meta(session_id: SessionId) -> RecordMeta {
    RecordMeta {
        session_id: Some(session_id.0),
        pane_id: None,
        client_id: None,
    }
}

impl SessionRuntimeManager {
    /// Write the layout of every session, as a recording that begins needs it.
    pub(super) fn record_layouts(&mut self) {
        self.recorded_layouts.0.clear();
        self.record_layout_changes();
    }

    /// Write the layouts that changed since they were last written.
    pub(super) fn record_layout_changes(&mut self) {
        if self.host.recording.is_none() {
            return;
        }
        let closed: Vec<SessionId> = self
            .recorded_layouts
            .0
            .keys()
            .filter(|session_id| !self.runtimes.contains_key(session_id))
            .copied()
            .collect();
        for session_id in closed {
            let seen = self.recorded_layouts.0.remove(&session_id);
            if seen.is_some_and(|seen| seen.recorded.is_some()) {
                self.record_event(
                    session_id,
                    &RecordedEvent::SessionClosed {
                        session_id: session_id.0,
                    },
                );
            }
        }
        let changed: Vec<(SessionId, Stamp)> = self
            .runtimes
            .iter()
            .map(|(session_id, runtime)| (*session_id, Stamp::of(runtime)))
            .filter(|(session_id, stamp)| {
                self.recorded_layouts
                    .0
                    .get(session_id)
                    .is_none_or(|seen| seen.stamp != *stamp)
            })
            .collect();
        for (session_id, stamp) in changed {
            let accepted = self.host.recording.as_ref().is_some_and(|sink| {
                sink.0
                    .accepts(RecordingEventKind::ServerEvent, meta(session_id))
            });
            let recorded = accepted
                .then(|| self.recorded_layout(session_id))
                .flatten();
            let before = self
                .recorded_layouts
                .0
                .get(&session_id)
                .and_then(|seen| seen.recorded.as_ref());
            if let Some(layout) = &recorded
                && before != recorded.as_ref()
            {
                self.record_event(
                    session_id,
                    &RecordedEvent::Layout {
                        value: layout.clone(),
                    },
                );
            }
            self.recorded_layouts
                .0
                .insert(session_id, Seen { stamp, recorded });
        }
    }

    fn record_event(&self, session_id: SessionId, event: &RecordedEvent) {
        self.host
            .record_lazily(RecordingEventKind::ServerEvent, meta(session_id), || {
                RecordingPayload::ServerEvent {
                    event: bmux_ipc::Event::PluginBusEvent {
                        kind: EVENT_KIND.as_str().to_string(),
                        payload: serde_json::to_vec(event).unwrap_or_default(),
                    },
                }
            });
    }

    fn recorded_layout(&self, session_id: SessionId) -> Option<RecordedLayout> {
        let runtime = self.runtimes.get(&session_id)?;
        let root = scene_root_from_viewport(runtime.attach_viewport);
        let mut rects = BTreeMap::new();
        let mut layout = Vec::new();
        if let Some(node) = &runtime.layout_root {
            collect_layout_rects(node, root, &mut rects);
            push_nodes(node, &mut layout);
        }
        for surface in &runtime.floating_surfaces {
            rects.insert(surface.pane_id, surface.rect);
        }
        if let Some(zoomed) = runtime.zoomed_pane_id {
            rects.insert(zoomed, root);
        }
        let size_of = |pane_id: &Uuid, rect: Option<&LayoutRect>| match (
            runtime.attach_viewport,
            rect,
            runtime.panes.get(pane_id),
        ) {
            (Some(_), Some(rect), Some(pane)) => {
                let (rows, cols) = pane_pty_size(&self.padding_config, pane, *rect);
                RecordedSize { cols, rows }
            }
            _ => UNSIZED_PANE,
        };
        let floating = floating_pane_ids(runtime);
        let pane_ids = ordered_pane_ids(runtime);
        Some(RecordedLayout {
            session_id: session_id.0,
            size: runtime.attach_viewport.map(|_| RecordedSize {
                cols: root.w,
                rows: root.h,
            }),
            layout,
            floating_pane_ids: pane_ids
                .iter()
                .filter(|pane_id| floating.contains(pane_id))
                .copied()
                .collect(),
            panes: pane_ids
                .iter()
                .map(|pane_id| RecordedPane {
                    pane_id: *pane_id,
                    size: size_of(pane_id, rects.get(pane_id)),
                    exited: runtime
                        .panes
                        .get(pane_id)
                        .is_none_or(|pane| pane.exited.load(Ordering::SeqCst)),
                })
                .collect(),
            focused_pane_id: runtime.focused_pane_id,
            zoomed_pane_id: runtime.zoomed_pane_id,
        })
    }
}

fn push_nodes(node: &PaneLayoutNode, nodes: &mut Vec<RecordedNode>) {
    match node {
        PaneLayoutNode::Leaf { pane_id } => nodes.push(RecordedNode::Pane { pane_id: *pane_id }),
        PaneLayoutNode::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            // A ratio is within 0.1..=0.9, so its percentage fits.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let ratio_percent = (ratio * 100.0).round().clamp(0.0, 100.0) as u8;
            nodes.push(RecordedNode::Split {
                direction: match direction {
                    PaneSplitDirection::Vertical => RecordedSplitDirection::Vertical,
                    PaneSplitDirection::Horizontal => RecordedSplitDirection::Horizontal,
                },
                ratio_percent,
            });
            push_nodes(first, nodes);
            push_nodes(second, nodes);
        }
    }
}
