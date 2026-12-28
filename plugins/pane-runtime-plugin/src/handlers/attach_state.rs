//! Typed handlers for the `attach-runtime-state` interface.
//!
//! State queries dispatch through the registered
//! `SessionRuntimeManagerHandle`. JSON-encoded payloads (layout,
//! snapshot, pane-images) serialize the relevant IPC structs so
//! consumers can decode them without the plugin having to invent a
//! parallel BPDL representation of every field.

use bmux_attach_layout_protocol::{
    AttachPaneChunk, AttachPaneInputMode, AttachPaneMouseProtocol, AttachScene, PaneLayoutNode,
    PaneSummary,
};
use bmux_pane_runtime_plugin_api::attach_paced_frames_v1::PacedFrameSubscription;
use bmux_pane_runtime_plugin_api::attach_runtime_state::{
    AttachLayout as AttachLayoutRecord, AttachPaneFrames, AttachPaneFramesReset,
    AttachPaneGridSnapshot, AttachPaneGridWindow, AttachPaneImages, AttachPaneOutputBatch,
    AttachPaneOutputPush, AttachPaneSnapshot as AttachPaneSnapshotRecord,
    AttachSnapshot as AttachSnapshotRecord, AttachStateError, PaneChunk, PaneClipboardWrite,
    PaneFrame, PaneGridSnapshot, PaneGridWindow, PaneGridWindowRequest, PaneInputMode,
    PaneMouseProtocol, PaneOutputCursorRead, PaneScrollbackPin, PaneScrollbackUnpinAck,
};
use bmux_plugin_sdk::NativeServiceContext;
use bmux_session_models::{ClientId, SessionId};
use serde::{Deserialize, Serialize};
use switchy_uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistorySliceArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub pin_id: u64,
    pub capture_id: Uuid,
    pub line_index: u32,
    pub cell_offset: u32,
    pub max_columns: u32,
    pub max_text_bytes: u32,
}

pub fn history_slice(
    host: &crate::runtime::PaneRuntimeHost,
    req: &HistorySliceArgs,
    ctx: &NativeServiceContext,
) -> Result<
    bmux_pane_runtime_plugin_api::attach_runtime_state::HistorySliceV1,
    bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryFetchError,
> {
    use bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryFetchError;
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| HistoryFetchError::Runtime {
            error: failed("runtime unavailable"),
        })?;
    let (encoded, next_cell_offset, end_kind) = handle
        .0
        .attach_history_slice(
            SessionId(req.session_id),
            caller_client_id(ctx),
            req.pane_id,
            (req.pin_id, req.capture_id),
            (req.line_index as usize, req.cell_offset as usize),
            (req.max_columns as usize, req.max_text_bytes as usize),
        )
        .map_err(|error| history_fetch_error(&error))?;
    let end_kind = history_end(end_kind);
    Ok(
        bmux_pane_runtime_plugin_api::attach_runtime_state::HistorySliceV1 {
            encoded,
            next_cell_offset: next_cell_offset as u64,
            end_kind,
        },
    )
}

pub fn main_row_slice(
    host: &crate::runtime::PaneRuntimeHost,
    req: &HistorySliceArgs,
    ctx: &NativeServiceContext,
) -> Result<
    bmux_pane_runtime_plugin_api::attach_runtime_state::HistorySliceV1,
    bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryFetchError,
> {
    use bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryFetchError;
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| HistoryFetchError::Runtime {
            error: failed("runtime unavailable"),
        })?;
    let (encoded, next_cell_offset, end_kind) = handle
        .0
        .attach_main_row_slice(
            SessionId(req.session_id),
            caller_client_id(ctx),
            req.pane_id,
            (req.pin_id, req.capture_id),
            (req.line_index as usize, req.cell_offset as usize),
            (req.max_columns as usize, req.max_text_bytes as usize),
        )
        .map_err(|error| history_fetch_error(&error))?;
    let end_kind = history_end(end_kind);
    Ok(
        bmux_pane_runtime_plugin_api::attach_runtime_state::HistorySliceV1 {
            encoded,
            next_cell_offset: next_cell_offset as u64,
            end_kind,
        },
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureSlicesArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub pin_id: u64,
    pub capture_id: Uuid,
    pub main_rows: bool,
    pub line_index: u32,
    pub cell_offset: u32,
    pub descending: bool,
    pub max_lines: u32,
    pub max_columns: u32,
    pub max_text_bytes: u32,
    pub max_reply_bytes: u32,
}

/// `attach-capture-slices-v1`'s `read-capture-slices`: consecutive slices of
/// the caller's pin in one reply.
pub fn capture_slices(
    host: &crate::runtime::PaneRuntimeHost,
    req: &CaptureSlicesArgs,
    ctx: &NativeServiceContext,
) -> Result<
    bmux_pane_runtime_plugin_api::attach_capture_slices_v1::CaptureSlices,
    bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryFetchError,
> {
    use bmux_pane_runtime_plugin_api::attach_capture_slices_v1::{CaptureSlice, CaptureSlices};
    use bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryFetchError;
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| HistoryFetchError::Runtime {
            error: failed("runtime unavailable"),
        })?;
    let read = handle
        .0
        .attach_capture_slices(
            SessionId(req.session_id),
            caller_client_id(ctx),
            req.pane_id,
            (req.pin_id, req.capture_id),
            &bmux_pane_runtime_state::CaptureSlicesRequest {
                main_rows: req.main_rows,
                position: (req.line_index as usize, req.cell_offset as usize),
                descending: req.descending,
                max_lines: req.max_lines as usize,
                limits: (req.max_columns as usize, req.max_text_bytes as usize),
                max_reply_bytes: req.max_reply_bytes as usize,
            },
        )
        .map_err(|error| history_fetch_error(&error))?;
    let slices = read
        .slices
        .into_iter()
        .map(|slice| {
            Ok(CaptureSlice {
                line_index: u32::try_from(slice.line_index)
                    .map_err(|_| HistoryFetchError::InvalidOffset)?,
                cell_offset: u32::try_from(slice.cell_offset)
                    .map_err(|_| HistoryFetchError::InvalidOffset)?,
                encoded: slice.encoded,
                next_cell_offset: slice.next_cell_offset as u64,
                end_kind: history_end(slice.end),
            })
        })
        .collect::<Result<Vec<_>, HistoryFetchError>>()?;
    Ok(CaptureSlices {
        styles: read.styles,
        slices,
    })
}

pub fn search_place(
    place: &bmux_pane_runtime_plugin_api::attach_history_search_v1::HistoryPlace,
) -> bmux_terminal_grid::SearchPlace {
    bmux_terminal_grid::SearchPlace {
        line: place.line,
        column: place.column as usize,
    }
}

/// `attach-history-search-v1`'s `search-history`: one step of a search.
pub fn search_history(
    host: &crate::runtime::PaneRuntimeHost,
    session_id: SessionId,
    pane_id: Uuid,
    request: &bmux_pane_runtime_state::HistorySearchRequest,
    ctx: &NativeServiceContext,
) -> Result<
    bmux_pane_runtime_plugin_api::attach_history_search_v1::HistorySearchStep,
    bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryFetchError,
> {
    use bmux_pane_runtime_plugin_api::attach_history_search_v1::{
        HistoryMatch, HistoryPlace, HistorySearchStep,
    };
    use bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryFetchError;
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| HistoryFetchError::Runtime {
            error: failed("runtime unavailable"),
        })?;
    let found = handle
        .0
        .attach_history_search(session_id, caller_client_id(ctx), pane_id, request)
        .map_err(|error| history_fetch_error(&error))?;
    let number = |value: usize| u32::try_from(value).map_err(|_| HistoryFetchError::InvalidOffset);
    let place = |place: bmux_terminal_grid::SearchPlace| {
        Ok::<_, HistoryFetchError>(HistoryPlace {
            line: place.line,
            column: number(place.column)?,
        })
    };
    let matches = found
        .step
        .matches
        .into_iter()
        .map(|found| {
            Ok(HistoryMatch {
                start: place(found.start)?,
                end: place(found.end)?,
                row: found.row,
            })
        })
        .collect::<Result<Vec<_>, HistoryFetchError>>()?;
    Ok(HistorySearchStep {
        matches,
        next: found.step.next.map(place).transpose()?,
        history_id: found.history_id,
        width: number(found.width)?,
        screen_rows: number(found.screen_rows)?,
        total_scrolled_rows: found.total_scrolled_rows,
        oldest_line: found.oldest_line,
        settled_line: found.settled_line,
        alternate_screen: found.alternate_screen,
    })
}

fn history_fetch_error(
    error: &bmux_pane_runtime_state::HistoryFetchError,
) -> bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryFetchError {
    use bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryFetchError;
    match error {
        bmux_pane_runtime_state::HistoryFetchError::StaleCapture => HistoryFetchError::StaleCapture,
        bmux_pane_runtime_state::HistoryFetchError::Unavailable => HistoryFetchError::Unavailable,
        bmux_pane_runtime_state::HistoryFetchError::InvalidOffset => {
            HistoryFetchError::InvalidOffset
        }
        bmux_pane_runtime_state::HistoryFetchError::BudgetExhausted => {
            HistoryFetchError::BudgetExhausted
        }
        bmux_pane_runtime_state::HistoryFetchError::Runtime(error) => HistoryFetchError::Runtime {
            error: attach_runtime_error(*error),
        },
    }
}

const fn history_end(
    end: bmux_pane_runtime_state::HistoryEnd,
) -> bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryEnd {
    use bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryEnd;
    match end {
        bmux_pane_runtime_state::HistoryEnd::Continue => HistoryEnd::Continue,
        bmux_pane_runtime_state::HistoryEnd::HardBreak => HistoryEnd::HardBreak,
        bmux_pane_runtime_state::HistoryEnd::Open => HistoryEnd::Open,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachLayoutArgs {
    pub session_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachSnapshotArgs {
    pub session_id: Uuid,
    pub max_bytes_per_pane: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachPaneSnapshotArgs {
    pub session_id: Uuid,
    pub pane_ids: Vec<Uuid>,
    pub max_bytes_per_pane: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachPaneOutputBatchArgs {
    pub session_id: Uuid,
    pub pane_ids: Vec<Uuid>,
    pub max_bytes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneOutputCursorArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub cursor: u64,
    pub max_bytes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneGridSnapshotArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub max_rows: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachPaneGridSnapshotArgs {
    pub session_id: Uuid,
    pub pane_ids: Vec<Uuid>,
    pub max_rows_per_pane: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachPaneGridWindowArgs {
    pub session_id: Uuid,
    pub windows: Vec<PaneGridWindowRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachPaneScrollbackPinArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(
    clippy::struct_field_names,
    reason = "fields mirror the generated BPDL request contract"
)]
pub struct AttachPaneScrollbackUnpinArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub pin_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachPaneFramesArgs {
    pub session_id: Uuid,
    pub pane_ids: Vec<Uuid>,
    pub max_history_lines: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachPaneFramesResetArgs {
    pub session_id: Uuid,
    pub pane_ids: Vec<Uuid>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ObservedPaneArg {
    pub session_id: Uuid,
    pub pane_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservePaneFramesArgs {
    pub client_id: Uuid,
    pub targets: Vec<ObservedPaneArg>,
    pub max_history_lines: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservePaneFramesResetArgs {
    pub client_id: Uuid,
    pub targets: Vec<ObservedPaneArg>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachPaneImagesArgs {
    pub session_id: Uuid,
    pub pane_ids: Vec<Uuid>,
    pub since_sequences: Vec<u64>,
}

fn failed(reason: impl Into<String>) -> AttachStateError {
    AttachStateError::Failed {
        reason: reason.into(),
    }
}

fn attach_runtime_error(error: bmux_pane_runtime_state::SessionRuntimeError) -> AttachStateError {
    match error {
        bmux_pane_runtime_state::SessionRuntimeError::NotAttached => AttachStateError::NotAttached,
        // Runtime lookup failures can refer to a pane or a session. Do not claim
        // that the session is missing when the runtime cannot distinguish them.
        error => failed(error.to_string()),
    }
}

pub(super) fn caller_client_id(ctx: &NativeServiceContext) -> ClientId {
    ctx.caller_client_id
        .map_or_else(|| ClientId(Uuid::nil()), ClientId)
}

#[derive(Serialize)]
struct LayoutPayload {
    panes: Vec<PaneSummary>,
    layout_root: PaneLayoutNode,
    scene: AttachScene,
    zoomed: bool,
}

pub fn attach_layout_state(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachLayoutArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachLayoutRecord, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let state = handle
        .0
        .attach_layout_state(SessionId(req.session_id), caller_client_id(ctx))
        .map_err(|_| AttachStateError::NotAttached)?;
    let payload = LayoutPayload {
        panes: state.panes,
        layout_root: state.layout_root,
        scene: state.scene,
        zoomed: state.zoomed,
    };
    let encoded =
        serde_json::to_vec(&payload).map_err(|e| failed(format!("encode layout payload: {e}")))?;
    Ok(AttachLayoutRecord {
        session_id: req.session_id,
        context_id: None,
        focused_pane_id: state.focused_pane_id,
        encoded,
    })
}

#[derive(Serialize)]
struct SnapshotLayoutPayload {
    panes: Vec<PaneSummary>,
    layout_root: PaneLayoutNode,
    scene: AttachScene,
}

pub fn attach_snapshot_state(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachSnapshotArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachSnapshotRecord, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let state = handle
        .0
        .attach_snapshot_state(
            SessionId(req.session_id),
            caller_client_id(ctx),
            req.max_bytes_per_pane as usize,
        )
        .map_err(|_| AttachStateError::NotAttached)?;
    let layout_payload = SnapshotLayoutPayload {
        panes: state.panes,
        layout_root: state.layout_root,
        scene: state.scene,
    };
    let layout_encoded = serde_json::to_vec(&layout_payload)
        .map_err(|e| failed(format!("encode layout payload: {e}")))?;
    Ok(AttachSnapshotRecord {
        session_id: req.session_id,
        context_id: None,
        focused_pane_id: state.focused_pane_id,
        zoomed: state.zoomed,
        layout_encoded,
        chunks: state.chunks.into_iter().map(chunk_to_record).collect(),
        pane_mouse_protocols: state
            .pane_mouse_protocols
            .into_iter()
            .map(mouse_to_record)
            .collect(),
        pane_input_modes: state
            .pane_input_modes
            .into_iter()
            .map(input_mode_to_record)
            .collect(),
    })
}

pub fn attach_pane_snapshot_state(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneSnapshotArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneSnapshotRecord, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let state = handle
        .0
        .attach_pane_snapshot_state(
            SessionId(req.session_id),
            caller_client_id(ctx),
            &req.pane_ids,
            req.max_bytes_per_pane as usize,
        )
        .map_err(|_| AttachStateError::NotAttached)?;
    Ok(AttachPaneSnapshotRecord {
        chunks: state.chunks.into_iter().map(chunk_to_record).collect(),
        pane_mouse_protocols: state
            .pane_mouse_protocols
            .into_iter()
            .map(mouse_to_record)
            .collect(),
        pane_input_modes: state
            .pane_input_modes
            .into_iter()
            .map(input_mode_to_record)
            .collect(),
    })
}

pub fn attach_pane_output_batch(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneOutputBatchArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneOutputBatch, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let (chunks, output_still_pending) = handle.0.attach_pane_output_batch_with_dirty_check(
        SessionId(req.session_id),
        caller_client_id(ctx),
        &req.pane_ids,
        req.max_bytes as usize,
        bmux_pane_runtime_state::OutputReader::Request,
    );
    let chunks = chunks.map_err(|_| AttachStateError::NotAttached)?;
    Ok(AttachPaneOutputBatch {
        chunks: chunks.into_iter().map(chunk_to_record).collect(),
        output_still_pending,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachPaneOutputPushArgs {
    pub session_id: Uuid,
    pub pane_ids: Vec<Uuid>,
    pub max_bytes: u32,
}

/// Push the caller's output for the panes instead of it reading them (see `output_push`).
pub fn attach_pane_output_push(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneOutputPushArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneOutputPush, AttachStateError> {
    let client = ctx.caller_client_id.ok_or(AttachStateError::NotAttached)?;
    Ok(AttachPaneOutputPush {
        enabled: super::output_push::subscribe(
            host,
            client,
            req.session_id,
            req.pane_ids.clone(),
            req.max_bytes as usize,
        ),
    })
}

pub fn pane_output_cursor_state(
    host: &crate::runtime::PaneRuntimeHost,
    req: &PaneOutputCursorArgs,
) -> Result<PaneOutputCursorRead, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let read = handle
        .0
        .read_pane_output_at(
            SessionId(req.session_id),
            req.pane_id,
            req.cursor,
            usize::try_from(req.max_bytes).unwrap_or(usize::MAX),
        )
        .map_err(|error| failed(error.to_string()))?;
    Ok(PaneOutputCursorRead {
        data: read.bytes,
        retained_start: read.retained_start,
        stream_start: read.stream_start,
        stream_end: read.stream_end,
        source_end: read.source_end,
        stream_gap: read.stream_gap,
    })
}

pub fn pane_grid_snapshot_state(
    host: &crate::runtime::PaneRuntimeHost,
    req: &PaneGridSnapshotArgs,
) -> Result<PaneGridSnapshot, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let state = handle
        .0
        .attach_grid_snapshot_state(
            SessionId(req.session_id),
            ClientId(Uuid::nil()),
            &[req.pane_id],
            usize::try_from(req.max_rows).unwrap_or(usize::MAX),
        )
        .map_err(|error| failed(error.to_string()))?;
    state
        .snapshots
        .into_iter()
        .find(|snapshot| snapshot.pane_id == req.pane_id)
        .map(|snapshot| PaneGridSnapshot {
            pane_id: snapshot.pane_id,
            stream_end: snapshot.stream_end,
            encoded: snapshot.encoded,
        })
        .ok_or_else(|| failed("pane snapshot is missing"))
}

pub fn attach_pane_grid_snapshot_state(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneGridSnapshotArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneGridSnapshot, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let state = handle
        .0
        .attach_grid_snapshot_state(
            SessionId(req.session_id),
            caller_client_id(ctx),
            &req.pane_ids,
            req.max_rows_per_pane as usize,
        )
        .map_err(attach_runtime_error)?;
    Ok(AttachPaneGridSnapshot {
        snapshots: state
            .snapshots
            .into_iter()
            .map(|snapshot| PaneGridSnapshot {
                pane_id: snapshot.pane_id,
                stream_end: snapshot.stream_end,
                encoded: snapshot.encoded,
            })
            .collect(),
    })
}

pub fn attach_pane_grid_window_state(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneGridWindowArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneGridWindow, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let windows = req
        .windows
        .iter()
        .map(
            |window| bmux_pane_runtime_state::AttachPaneGridWindowRequest {
                pane_id: window.pane_id,
                scrollback_offset: window.scrollback_offset as usize,
                rows: window.rows as usize,
                anchor_total_scrolled_rows: window.anchor_total_scrolled_rows,
                pin_id: window.pin_id,
            },
        )
        .collect::<Vec<_>>();
    let state = handle
        .0
        .attach_grid_window_state(SessionId(req.session_id), caller_client_id(ctx), &windows)
        .map_err(attach_runtime_error)?;
    Ok(AttachPaneGridWindow {
        windows: state
            .windows
            .into_iter()
            .map(|window| PaneGridWindow {
                pane_id: window.pane_id,
                scrollback_offset: u32::try_from(window.scrollback_offset).unwrap_or(u32::MAX),
                max_scrollback_offset: u32::try_from(window.max_scrollback_offset)
                    .unwrap_or(u32::MAX),
                total_scrolled_rows: window.total_scrolled_rows,
                anchor_delta_rows: u32::try_from(window.anchor_delta_rows).unwrap_or(u32::MAX),
                anchor_clamped: window.anchor_clamped,
                stream_end: window.stream_end,
                encoded: window.encoded,
            })
            .collect(),
    })
}

pub fn attach_pane_scrollback_pin(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneScrollbackPinArgs,
    ctx: &NativeServiceContext,
) -> Result<PaneScrollbackPin, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let pin = handle
        .0
        .attach_scrollback_pin(
            SessionId(req.session_id),
            caller_client_id(ctx),
            req.pane_id,
        )
        .map_err(attach_runtime_error)?;
    Ok(PaneScrollbackPin {
        pane_id: pin.pane_id,
        pin_id: pin.pin_id,
        total_scrolled_rows: pin.total_scrolled_rows,
        max_scrollback_offset: u32::try_from(pin.max_scrollback_offset).unwrap_or(u32::MAX),
        stream_end: pin.stream_end,
    })
}

pub fn history_capture(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneScrollbackPinArgs,
    ctx: &NativeServiceContext,
) -> Result<bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryCaptureV1, AttachStateError>
{
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("runtime unavailable"))?;
    let captured = handle
        .0
        .attach_scrollback_pin(
            SessionId(req.session_id),
            caller_client_id(ctx),
            req.pane_id,
        )
        .map_err(attach_runtime_error)?;
    Ok(
        bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryCaptureV1 {
            width: captured.width,
            height: captured.height,
            history_truncated: captured.history_truncated,
            history_line_count: captured.history_line_count as u64,
            capture_id: captured.capture_id,
            pin: PaneScrollbackPin {
                pane_id: captured.pane_id,
                pin_id: captured.pin_id,
                total_scrolled_rows: captured.total_scrolled_rows,
                max_scrollback_offset: u32::try_from(captured.max_scrollback_offset)
                    .unwrap_or(u32::MAX),
                stream_end: captured.stream_end,
            },
        },
    )
}

pub fn attach_pane_scrollback_unpin(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneScrollbackUnpinArgs,
    ctx: &NativeServiceContext,
) -> Result<PaneScrollbackUnpinAck, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let ack = handle
        .0
        .attach_scrollback_unpin(
            SessionId(req.session_id),
            caller_client_id(ctx),
            req.pane_id,
            req.pin_id,
        )
        .map_err(attach_runtime_error)?;
    Ok(PaneScrollbackUnpinAck {
        pane_id: ack.pane_id,
        pin_id: ack.pin_id,
        released: ack.released,
    })
}

/// `attach-pane-frames`: frames bringing the caller's replicas of the panes level with their
/// grids.
pub fn attach_pane_frames(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneFramesArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneFrames, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let (frames, frames_still_pending) = handle
        .0
        .attach_pane_frames(
            SessionId(req.session_id),
            caller_client_id(ctx),
            &req.pane_ids,
            req.max_history_lines as usize,
            bmux_pane_runtime_state::OutputReader::Request,
        )
        .map_err(attach_runtime_error)?;
    Ok(frames_record(frames, frames_still_pending))
}

/// Frames as the contract carries them.
pub(super) fn frames_record(
    frames: Vec<bmux_pane_runtime_state::AttachPaneFrame>,
    frames_still_pending: bool,
) -> AttachPaneFrames {
    AttachPaneFrames {
        frames: frames
            .into_iter()
            .map(|frame| PaneFrame {
                pane_id: frame.pane_id,
                sync_update_active: frame.sync_update_active,
                sync_updates_ended: frame.sync_updates_ended,
                encoded: frame.encoded,
                replay_markers: frame.replay_markers,
                clipboard_writes: frame
                    .clipboard_writes
                    .into_iter()
                    .map(|write| PaneClipboardWrite {
                        selection: write.selection,
                        text: write.text,
                    })
                    .collect(),
            })
            .collect(),
        frames_still_pending,
    }
}

/// `attach-pane-frames-reset`: the caller's replicas of the panes start over.
pub fn attach_pane_frames_reset(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneFramesResetArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneFramesReset, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    handle
        .0
        .reset_attach_pane_frames(
            SessionId(req.session_id),
            caller_client_id(ctx),
            &req.pane_ids,
        )
        .map_err(attach_runtime_error)?;
    // A client whose frames are pushed is pushed its reset frames.
    if let Some(client) = ctx.caller_client_id {
        super::output_push::frames_reset(host, client);
    }
    Ok(AttachPaneFramesReset {
        panes: u32::try_from(req.pane_ids.len()).unwrap_or(u32::MAX),
    })
}

/// `attach-pane-frame-push`: push the caller's frames for the panes (see `output_push`).
pub fn attach_pane_frame_push(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneFramesArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneOutputPush, AttachStateError> {
    let client = ctx.caller_client_id.ok_or(AttachStateError::NotAttached)?;
    Ok(AttachPaneOutputPush {
        enabled: super::output_push::subscribe_frames(
            host,
            client,
            req.session_id,
            req.pane_ids.clone(),
            req.max_history_lines as usize,
        ),
    })
}

/// `attach-paced-frames-v1`'s `subscribe`: push the caller's frames for the panes, paced by it
/// (see `output_push`).
pub fn subscribe_paced_frames(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneFramesArgs,
    window: u32,
    ctx: &NativeServiceContext,
) -> Result<PacedFrameSubscription, AttachStateError> {
    let client = ctx.caller_client_id.ok_or(AttachStateError::NotAttached)?;
    let pacing = super::output_push::subscribe_paced_frames(
        host,
        client,
        req.session_id,
        req.pane_ids.clone(),
        req.max_history_lines as usize,
        window,
    );
    Ok(pacing.map_or(
        PacedFrameSubscription {
            enabled: false,
            stream: 0,
            window: 0,
        },
        |pacing| PacedFrameSubscription {
            enabled: true,
            stream: pacing.stream(),
            window: pacing.window(),
        },
    ))
}

/// `attach-paced-frames-v1`'s `applied`: the caller applied its paced pushes through `sequence`.
pub fn paced_frames_applied(
    host: &crate::runtime::PaneRuntimeHost,
    stream: u64,
    sequence: u64,
    ctx: &NativeServiceContext,
) -> Result<(), AttachStateError> {
    let client = ctx.caller_client_id.ok_or(AttachStateError::NotAttached)?;
    super::output_push::paced_frames_applied(host, client, stream, sequence).map_err(|over| {
        AttachStateError::Failed {
            reason: format!(
                "paced frame push {} of stream {stream} reported applied, but only {} were sent",
                over.sequence, over.sent
            ),
        }
    })
}

/// The cluster plugin, in process, authorizes frame observers; nothing else may name a client.
fn authorize_observer(ctx: &NativeServiceContext) -> Result<(), AttachStateError> {
    match super::spawn::caller_provenance(ctx) {
        Ok(bmux_plugin::StreamOrigin::HostInternal)
            if ctx.request.caller_plugin_id == "bmux.cluster" =>
        {
            Ok(())
        }
        _ => Err(AttachStateError::Failed {
            reason: "frame observers are registered by the cluster plugin only".to_string(),
        }),
    }
}

/// `observe-pane-frames`: push frames of panes to a client as an observer.
pub fn observe_pane_frames(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ObservePaneFramesArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneOutputPush, AttachStateError> {
    authorize_observer(ctx)?;
    Ok(AttachPaneOutputPush {
        enabled: super::output_push::observe_frames(
            host,
            req.client_id,
            req.targets
                .iter()
                .map(|target| (target.session_id, target.pane_id))
                .collect(),
            req.max_history_lines as usize,
        ),
    })
}

/// `observe-pane-frames-reset`: an observer's replicas start over.
pub fn observe_pane_frames_reset(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ObservePaneFramesResetArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneFramesReset, AttachStateError> {
    authorize_observer(ctx)?;
    let handle = host
        .registered_session_runtime()
        .ok_or(AttachStateError::SessionNotFound)?;
    let targets: Vec<(SessionId, Uuid)> = req
        .targets
        .iter()
        .map(|target| (SessionId(target.session_id), target.pane_id))
        .collect();
    handle
        .0
        .reset_observed_pane_frames(ClientId(req.client_id), &targets)
        .map_err(attach_runtime_error)?;
    Ok(AttachPaneFramesReset {
        panes: u32::try_from(targets.len()).unwrap_or(u32::MAX),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryImagesArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub pin_id: u64,
    pub capture_id: Uuid,
    pub width: u16,
    pub scrollback_offset: u32,
    pub rows: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnchoredHistoryImagesArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub pin_id: u64,
    pub capture_id: Uuid,
    pub width: u16,
    pub line_index: u32,
    pub column: u32,
    pub rows: u16,
}

pub fn history_images_anchored(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AnchoredHistoryImagesArgs,
    ctx: &NativeServiceContext,
) -> Result<bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryImagesV1, AttachStateError> {
    let encoded = crate::runtime::captured_image_window_anchored(host, req, caller_client_id(ctx))
        .map_err(|error| failed(error.to_string()))?;
    Ok(
        bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryImagesV1 {
            capture_id: req.capture_id,
            encoded,
        },
    )
}

pub fn history_images(
    host: &crate::runtime::PaneRuntimeHost,
    req: &HistoryImagesArgs,
    ctx: &NativeServiceContext,
) -> Result<bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryImagesV1, AttachStateError> {
    let encoded = crate::runtime::captured_image_window(host, req, caller_client_id(ctx))
        .map_err(|error| failed(error.to_string()))?;
    Ok(
        bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryImagesV1 {
            capture_id: req.capture_id,
            encoded,
        },
    )
}

pub fn history_images_reflowed(
    host: &crate::runtime::PaneRuntimeHost,
    req: &HistoryImagesArgs,
    ctx: &NativeServiceContext,
) -> Result<bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryImagesV1, AttachStateError> {
    let encoded = crate::runtime::captured_image_window_reflowed(host, req, caller_client_id(ctx))
        .map_err(|error| failed(error.to_string()))?;
    Ok(
        bmux_pane_runtime_plugin_api::attach_runtime_state::HistoryImagesV1 {
            capture_id: req.capture_id,
            encoded,
        },
    )
}

/// The images of a session's panes, for a caller attached to (or observing)
/// that session, as its output is (see [`attach_pane_output_batch`]).
pub fn attach_pane_images(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachPaneImagesArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachPaneImages, AttachStateError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    if !handle
        .0
        .client_is_attached(SessionId(req.session_id), caller_client_id(ctx))
    {
        return Err(AttachStateError::NotAttached);
    }
    let deltas = handle.0.attach_pane_image_deltas(
        SessionId(req.session_id),
        &req.pane_ids,
        &req.since_sequences,
        None,
    );
    let encoded = serde_json::to_vec(&deltas)
        .map_err(|e| failed(format!("encode pane-images deltas: {e}")))?;
    Ok(AttachPaneImages { encoded })
}

pub(super) fn chunk_to_record(chunk: AttachPaneChunk) -> PaneChunk {
    PaneChunk {
        pane_id: chunk.pane_id,
        data: chunk.data,
        stream_start: chunk.stream_start,
        stream_end: chunk.stream_end,
        stream_gap: chunk.stream_gap,
        sync_update_active: chunk.sync_update_active,
    }
}

fn mouse_to_record(mouse: AttachPaneMouseProtocol) -> PaneMouseProtocol {
    let encoded = serde_json::to_vec(&mouse.protocol).unwrap_or_default();
    PaneMouseProtocol {
        pane_id: mouse.pane_id,
        encoded,
    }
}

fn input_mode_to_record(mode: AttachPaneInputMode) -> PaneInputMode {
    let encoded = serde_json::to_vec(&mode.mode).unwrap_or_default();
    PaneInputMode {
        pane_id: mode.pane_id,
        encoded,
    }
}

#[cfg(test)]
mod tests {
    use super::attach_runtime_error;
    use bmux_pane_runtime_plugin_api::attach_runtime_state::AttachStateError;
    use bmux_pane_runtime_state::SessionRuntimeError;

    #[test]
    fn structured_runtime_errors_preserve_attachment_and_failure_distinction() {
        assert!(matches!(
            attach_runtime_error(SessionRuntimeError::NotAttached),
            AttachStateError::NotAttached
        ));
        for error in [
            SessionRuntimeError::NotFound,
            SessionRuntimeError::Closed,
            SessionRuntimeError::ResponseBudgetExceeded,
        ] {
            let AttachStateError::Failed { reason } = attach_runtime_error(error) else {
                panic!("runtime failure must not be reported as an attachment failure");
            };
            assert_eq!(reason, error.to_string());
        }
    }
}
