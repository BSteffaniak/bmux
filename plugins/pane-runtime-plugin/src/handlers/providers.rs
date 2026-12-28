//! The generated async providers of the pane runtime's terminal execution,
//! presentation, input, spawn, readiness and attach-state interfaces.
//!
//! Every operation is admitted as every pane command is (an observer
//! connection only observes; the route must be authorized) and runs its
//! synchronous body on the host's blocking pool under the invocation's input
//! authority ([`settled`]).

use bmux_pane_runtime_plugin_api::attach_capture_slices_v1::{
    self as capture_slices_api, CaptureRegion, CaptureSlices,
};
use bmux_pane_runtime_plugin_api::attach_captured_images_v1::{
    self as captured_images_api, CapturedImages,
};
use bmux_pane_runtime_plugin_api::attach_history_search_v1::{
    self as history_search_api, HistoryPlace, HistorySearchStep, SearchCapture,
};
use bmux_pane_runtime_plugin_api::attach_image_contents_v1::{
    self as contents_api, ContentError, ContentPart, PaneImageDeltas,
};
use bmux_pane_runtime_plugin_api::attach_paced_frames_v1::{
    self as paced_frames_api, PacedFrameSubscription,
};
use bmux_pane_runtime_plugin_api::attach_runtime_state::{
    self as attach_state_api, AttachLayout, AttachPaneFrames, AttachPaneFramesReset,
    AttachPaneGridSnapshot, AttachPaneGridWindow, AttachPaneImages, AttachPaneOutputBatch,
    AttachPaneOutputPush, AttachPaneSnapshot, AttachSnapshot, AttachStateError, HistoryCaptureV1,
    HistoryFetchError, HistoryImagesV1, HistorySliceV1, ObservedPane, PaneGridSnapshot,
    PaneGridWindowRequest, PaneOutputCursorRead, PaneScrollbackPin, PaneScrollbackUnpinAck,
};
use bmux_pane_runtime_plugin_api::pane_runtime_capture_v1::{
    self as capture_api, CaptureExtent, CaptureHistory, CapturePart,
};
use bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::{self as environment_api};
use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
    TerminalExecutionError, TerminalExecutionRef, TerminalExecutionScreen,
    TerminalLaunchReservation, TerminalProgramOptions, TerminalRecoveryError,
};
use bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::{
    self as human_input_api, HumanInputAck, HumanInputCapabilities, HumanInputError,
    HumanInputStream,
};
use bmux_pane_runtime_plugin_api::pane_runtime_live_presentation_v1::{
    self as live_api, LiveCapabilities, LiveCursor, LiveError, LiveFrame,
};
use bmux_pane_runtime_plugin_api::pane_runtime_output_filters_v1::{
    self as filters_api, OutputFilterError, OutputRule,
};
use bmux_pane_runtime_plugin_api::pane_runtime_pointer_grid_v3::{
    self as pointer_grid_api, GridCapabilities,
};
use bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::{
    self as presentation_api, PresentationCapabilities, TerminalCaptureFormat, TerminalEventBatch,
};
use bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::{
    self as wait_api, PresentationFrame, WaitCapabilities, WaitError,
};
use bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::{
    self as readiness_api, ManagedIdleStatus, ManagedPreparationLease, RuntimeReadiness,
};
use bmux_pane_runtime_plugin_api::pane_runtime_recording_v1 as recording_api;
use bmux_pane_runtime_plugin_api::pane_runtime_shared_input_v1 as shared_input_api;
use bmux_pane_runtime_plugin_api::pane_runtime_spawn_v1::{
    self as spawn_api, DirectoryObservation, SourceExecution, SpawnError,
};
use bmux_pane_runtime_plugin_api::pane_runtime_view_size_v1 as view_size_api;
use bmux_plugin_sdk::ServiceResponse;
use bmux_plugin_sdk::author::{self, Call};
use bmux_session_models::SessionId;
use switchy_uuid::Uuid;

use super::attach_commands::settled_admitted;
use super::attach_state::{
    self, AnchoredHistoryImagesArgs, AttachLayoutArgs, AttachPaneFramesArgs,
    AttachPaneFramesResetArgs, AttachPaneGridSnapshotArgs, AttachPaneGridWindowArgs,
    AttachPaneImagesArgs, AttachPaneOutputBatchArgs, AttachPaneOutputPushArgs,
    AttachPaneScrollbackPinArgs, AttachPaneScrollbackUnpinArgs, AttachPaneSnapshotArgs,
    AttachSnapshotArgs, HistoryImagesArgs, HistorySliceArgs, ObservePaneFramesArgs,
    ObservePaneFramesResetArgs, ObservedPaneArg, PaneGridSnapshotArgs, PaneOutputCursorArgs,
};
use super::pane_commands::settled;
use crate::runtime::image_contents;
use super::{execution, human_input, live_presentation, pointer_grid, spawn};

/// A request the service boundary refused (an unsupported representation,
/// an unencodable answer), as the call's failure.
fn answered<T>(result: Result<T, ServiceResponse>) -> author::Result<T> {
    result.map_err(|response| {
        author::Error::failed(
            response
                .error
                .map_or_else(|| "request refused".to_string(), |error| error.message),
        )
    })
}

/// A creation the caller is not authorized for, as a recovery error.
fn denied(error: impl std::fmt::Debug) -> TerminalRecoveryError {
    TerminalRecoveryError::Denied {
        reason: format!("{error:?}"),
    }
}

type Recovery<T> = author::Result<Result<T, TerminalRecoveryError>>;
type Execution<T> = author::Result<Result<T, TerminalExecutionError>>;

impl environment_api::v1::PaneRuntimeEnvironmentV1 for crate::PaneRuntimePlugin {
    async fn capabilities(&self, cx: &Call) -> author::Result<u32> {
        settled(self, cx, |_, _| 2_u32).await
    }

    async fn reserve(
        &self,
        cx: &Call,
        launch_mutation_id: Uuid,
        options: TerminalProgramOptions,
        environment: Vec<environment_api::EnvironmentEntry>,
    ) -> Recovery<TerminalLaunchReservation> {
        let (host, ctx) = self.admitted(cx).await?;
        Ok(crate::runtime::reservations::reserve_environment(
            &host,
            launch_mutation_id,
            options,
            environment,
            spawn::creation_authorizer(&ctx),
        )
        .await)
    }
}

type AttachState<T> = author::Result<Result<T, AttachStateError>>;

impl contents_api::v1::AttachImageContentsV1 for crate::PaneRuntimePlugin {
    async fn image_deltas(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        since_sequences: Vec<u64>,
    ) -> author::Result<Result<PaneImageDeltas, AttachStateError>> {
        settled(self, cx, move |host, ctx| {
            image_contents::deltas(
                host,
                SessionId(session_id),
                &pane_ids,
                &since_sequences,
                attach_state::caller_client_id(ctx),
            )
        })
        .await
    }

    async fn content_part(
        &self,
        cx: &Call,
        session_id: Uuid,
        epoch: Uuid,
        id: u64,
        offset: u64,
        max_bytes: u32,
    ) -> author::Result<Result<ContentPart, ContentError>> {
        settled(self, cx, move |host, ctx| {
            image_contents::part(
                host,
                (SessionId(session_id), epoch, id),
                offset,
                max_bytes,
                attach_state::caller_client_id(ctx),
            )
        })
        .await
    }
}

impl history_search_api::v1::AttachHistorySearchV1 for crate::PaneRuntimePlugin {
    async fn search_history(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        capture: Option<SearchCapture>,
        text: String,
        ignore_case: bool,
        before: Option<HistoryPlace>,
    ) -> author::Result<Result<HistorySearchStep, HistoryFetchError>> {
        settled(self, cx, move |host, ctx| {
            attach_state::search_history(
                host,
                SessionId(session_id),
                pane_id,
                &bmux_pane_runtime_state::HistorySearchRequest {
                    pin: capture.map(|capture| (capture.pin_id, capture.capture_id)),
                    text,
                    ignore_case,
                    before: before.as_ref().map(attach_state::search_place),
                },
                ctx,
            )
        })
        .await
    }
}

impl captured_images_api::v1::AttachCapturedImagesV1 for crate::PaneRuntimePlugin {
    async fn captured_images(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        pin_id: u64,
        capture_id: Uuid,
        width: u16,
        line_index: u32,
        column: u32,
        rows: u16,
    ) -> author::Result<Result<CapturedImages, AttachStateError>> {
        settled(self, cx, move |host, ctx| {
            image_contents::captured(
                host,
                &attach_state::AnchoredHistoryImagesArgs {
                    session_id,
                    pane_id,
                    pin_id,
                    capture_id,
                    width,
                    line_index,
                    column,
                    rows,
                },
                attach_state::caller_client_id(ctx),
            )
        })
        .await
    }
}

impl capture_slices_api::v1::AttachCaptureSlicesV1 for crate::PaneRuntimePlugin {
    async fn read_capture_slices(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        pin_id: u64,
        capture_id: Uuid,
        region: CaptureRegion,
        line_index: u32,
        cell_offset: u32,
        descending: bool,
        max_lines: u32,
        max_columns: u32,
        max_text_bytes: u32,
        max_reply_bytes: u32,
    ) -> author::Result<Result<CaptureSlices, HistoryFetchError>> {
        settled(self, cx, move |host, ctx| {
            attach_state::capture_slices(
                host,
                &attach_state::CaptureSlicesArgs {
                    session_id,
                    pane_id,
                    pin_id,
                    capture_id,
                    main_rows: region == CaptureRegion::MainRows,
                    line_index,
                    cell_offset,
                    descending,
                    max_lines,
                    max_columns,
                    max_text_bytes,
                    max_reply_bytes,
                },
                ctx,
            )
        })
        .await
    }
}

impl paced_frames_api::v1::AttachPacedFramesV1 for crate::PaneRuntimePlugin {
    async fn subscribe(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_history_lines: u32,
        window: u32,
    ) -> AttachState<PacedFrameSubscription> {
        settled(self, cx, move |host, ctx| {
            attach_state::subscribe_paced_frames(
                host,
                &AttachPaneFramesArgs {
                    session_id,
                    pane_ids,
                    max_history_lines,
                },
                window,
                ctx,
            )
        })
        .await
    }

    #[allow(
        clippy::unused_async_trait_impl,
        reason = "BPDL provider trait method is async; fast path updates in-memory pacing without blocking-pool or provenance hops"
    )]
    async fn applied(&self, cx: &Call, stream: u64, sequence: u64) -> AttachState<()> {
        let (host, ctx) = self.attach_invocation(cx)?;
        if ctx.cancellation.is_cancelled() {
            return Err(author::Error::failed(
                "paced frame acknowledgement cancelled",
            ));
        }
        if let Some(client) = ctx.caller_client_id
            && !super::attach_commands::observer_operation_allowed(
                &host,
                bmux_session_models::ClientId(client),
                &ctx.request.service.interface_id,
                &ctx.request.operation,
            )
        {
            return Err(author::Error::failed(
                "observer connection cannot mutate pane runtime",
            ));
        }
        Ok(attach_state::paced_frames_applied(
            &host, stream, sequence, &ctx,
        ))
    }
}

impl pointer_grid_api::v1::PaneRuntimePointerGridV3 for crate::PaneRuntimePlugin {
    async fn capabilities(&self, cx: &Call) -> author::Result<GridCapabilities> {
        settled(self, cx, |_, _| GridCapabilities {
            format_versions: vec![1],
        })
        .await
    }

    async fn snapshots(
        &self,
        cx: &Call,
        format_version: u32,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_rows_per_pane: u32,
    ) -> AttachState<AttachPaneGridSnapshot> {
        answered(
            settled(self, cx, move |host, ctx| {
                pointer_grid::select(format_version)?;
                Ok(attach_state::attach_pane_grid_snapshot_state(
                    host,
                    &AttachPaneGridSnapshotArgs {
                        session_id,
                        pane_ids,
                        max_rows_per_pane,
                    },
                    ctx,
                ))
            })
            .await?,
        )
    }

    async fn snapshot(
        &self,
        cx: &Call,
        format_version: u32,
        session_id: Uuid,
        pane_id: Uuid,
        max_rows: u32,
    ) -> AttachState<PaneGridSnapshot> {
        answered(
            settled(self, cx, move |host, _| {
                pointer_grid::select(format_version)?;
                Ok(attach_state::pane_grid_snapshot_state(
                    host,
                    &PaneGridSnapshotArgs {
                        session_id,
                        pane_id,
                        max_rows,
                    },
                ))
            })
            .await?,
        )
    }

    async fn frames(
        &self,
        cx: &Call,
        format_version: u32,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_history_lines: u32,
    ) -> AttachState<AttachPaneFrames> {
        answered(
            settled(self, cx, move |host, ctx| {
                pointer_grid::select(format_version)?;
                Ok(attach_state::attach_pane_frames(
                    host,
                    &AttachPaneFramesArgs {
                        session_id,
                        pane_ids,
                        max_history_lines,
                    },
                    ctx,
                ))
            })
            .await?,
        )
    }

    async fn windows(
        &self,
        cx: &Call,
        format_version: u32,
        session_id: Uuid,
        windows: Vec<PaneGridWindowRequest>,
    ) -> AttachState<AttachPaneGridWindow> {
        answered(
            settled(self, cx, move |host, ctx| {
                pointer_grid::select(format_version)?;
                Ok(attach_state::attach_pane_grid_window_state(
                    host,
                    &AttachPaneGridWindowArgs {
                        session_id,
                        windows,
                    },
                    ctx,
                ))
            })
            .await?,
        )
    }

    async fn screen(
        &self,
        cx: &Call,
        format_version: u32,
        execution: TerminalExecutionRef,
    ) -> Execution<TerminalExecutionScreen> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = execution::authorize(&ctx, &execution, "read").await;
        answered(
            settled_admitted(host, ctx, move |host, _| {
                pointer_grid::select(format_version)?;
                Ok(authorized.and_then(|()| crate::runtime::execution::screen(host, &execution)))
            })
            .await?,
        )
    }

    async fn wait_present(
        &self,
        cx: &Call,
        format_version: u32,
        execution: TerminalExecutionRef,
        after: Option<Vec<u8>>,
        timeout_ms: u32,
        max_bytes: u32,
    ) -> author::Result<Result<Option<PresentationFrame>, WaitError>> {
        let (host, ctx) = self.admitted(cx).await?;
        answered(pointer_grid::select(format_version))?;
        Ok(crate::runtime::execution::wait_present(
            &host,
            &execution,
            after.as_deref(),
            timeout_ms,
            max_bytes,
            || execution::authorize(&ctx, &execution, "read"),
        )
        .await)
    }

    async fn live_read(
        &self,
        cx: &Call,
        format_version: u32,
        execution: TerminalExecutionRef,
        after: Option<LiveCursor>,
        max_bytes: u32,
    ) -> author::Result<Result<Option<LiveFrame>, LiveError>> {
        let (host, ctx) = self.admitted(cx).await?;
        answered(pointer_grid::select(format_version))?;
        Ok(live_presentation::read(&host, &ctx, &execution, after.as_ref(), max_bytes).await)
    }

    async fn live_wait_present(
        &self,
        cx: &Call,
        format_version: u32,
        execution: TerminalExecutionRef,
        after: Option<LiveCursor>,
        timeout_ms: u32,
        max_bytes: u32,
    ) -> author::Result<Result<Option<LiveFrame>, LiveError>> {
        let (host, ctx) = self.admitted(cx).await?;
        answered(pointer_grid::select(format_version))?;
        Ok(live_presentation::wait_present(
            &host,
            &ctx,
            &execution,
            after.as_ref(),
            timeout_ms,
            max_bytes,
        )
        .await)
    }
}

impl live_api::v1::PaneRuntimeLivePresentationV1 for crate::PaneRuntimePlugin {
    async fn capabilities(&self, cx: &Call) -> author::Result<LiveCapabilities> {
        settled(self, cx, |_, _| live_presentation::capabilities()).await
    }

    async fn read(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        after: Option<LiveCursor>,
        max_bytes: u32,
    ) -> author::Result<Result<Option<LiveFrame>, LiveError>> {
        let (host, ctx) = self.admitted(cx).await?;
        answered(pointer_grid::legacy(
            live_presentation::read(&host, &ctx, &execution, after.as_ref(), max_bytes).await,
        ))
    }

    async fn wait_present(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        after: Option<LiveCursor>,
        timeout_ms: u32,
        max_bytes: u32,
    ) -> author::Result<Result<Option<LiveFrame>, LiveError>> {
        let (host, ctx) = self.admitted(cx).await?;
        answered(pointer_grid::legacy(
            live_presentation::wait_present(
                &host,
                &ctx,
                &execution,
                after.as_ref(),
                timeout_ms,
                max_bytes,
            )
            .await,
        ))
    }
}

impl wait_api::v1::PaneRuntimePresentationWaitV1 for crate::PaneRuntimePlugin {
    async fn capabilities(&self, cx: &Call) -> author::Result<WaitCapabilities> {
        settled(self, cx, |_, _| {
            crate::runtime::execution::presentation_wait_capabilities()
        })
        .await
    }

    async fn wait_present(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        after: Option<Vec<u8>>,
        timeout_ms: u32,
        max_bytes: u32,
    ) -> author::Result<Result<Option<PresentationFrame>, WaitError>> {
        let (host, ctx) = self.admitted(cx).await?;
        answered(pointer_grid::legacy(
            crate::runtime::execution::wait_present(
                &host,
                &execution,
                after.as_deref(),
                timeout_ms,
                max_bytes,
                || execution::authorize(&ctx, &execution, "read"),
            )
            .await,
        ))
    }
}

impl filters_api::v1::PaneRuntimeOutputFiltersV1 for crate::PaneRuntimePlugin {
    async fn set_rules(
        &self,
        cx: &Call,
        rules: Vec<OutputRule>,
    ) -> author::Result<Result<(), OutputFilterError>> {
        settled(self, cx, move |host, ctx| {
            crate::runtime::output_filters::set_rules(
                host.output_filters(),
                &ctx.request.caller_plugin_id,
                rules,
            )
        })
        .await
    }
}

impl view_size_api::v1::PaneRuntimeViewSizeV1 for crate::PaneRuntimePlugin {
    async fn resize_alternate(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        expected_grid_revision: u64,
        cols: u16,
        rows: u16,
    ) -> Execution<()> {
        // Authorized before the admitted capture prefix drains and again
        // after it (the drain may wait), before the resize commits.
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = execution::authorize(&ctx, &execution, "pane.resize").await;
        let target = execution.clone();
        let drained = settled_admitted(host.clone(), ctx.clone(), move |host, _| {
            authorized.and_then(|()| {
                crate::runtime::execution::drain_for_alternate_resize(host, &target, cols, rows)
            })
        })
        .await?;
        let drained = match drained {
            Ok(drained) => drained,
            Err(error) => return Ok(Err(error)),
        };
        let authorized = execution::authorize(&ctx, &execution, "pane.resize").await;
        settled_admitted(host, ctx, move |host, _| {
            authorized.and_then(|()| {
                crate::runtime::execution::commit_alternate_resize(
                    host,
                    &execution,
                    drained,
                    expected_grid_revision,
                    cols,
                    rows,
                )
            })
        })
        .await
    }
}

impl shared_input_api::v1::PaneRuntimeSharedInputV1 for crate::PaneRuntimePlugin {
    async fn share_input(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        shared: bool,
    ) -> Execution<()> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = execution::authorize(&ctx, &execution, "pane.direct_input").await;
        settled_admitted(host, ctx, move |host, _| {
            authorized
                .and_then(|()| crate::runtime::execution::share_input(host, &execution, shared))
        })
        .await
    }
}

impl capture_api::v1::PaneRuntimeCaptureV1 for crate::PaneRuntimePlugin {
    async fn extent(&self, cx: &Call, execution: TerminalExecutionRef) -> Recovery<CaptureExtent> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = spawn::authorize_session(&ctx, execution.session_id, "read").await;
        settled_admitted(host, ctx, move |host, _| {
            authorized
                .map_err(denied)
                .and_then(|()| crate::runtime::reservations::capture_extent(host, &execution))
        })
        .await
    }

    async fn events(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        offset: u64,
        max_bytes: u32,
    ) -> Recovery<CapturePart> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = spawn::authorize_session(&ctx, execution.session_id, "read").await;
        settled_admitted(host, ctx, move |host, _| {
            authorized.map_err(denied).and_then(|()| {
                crate::runtime::reservations::capture_part(host, &execution, offset, max_bytes)
            })
        })
        .await
    }

    async fn history(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        max_lines: u32,
    ) -> Execution<CaptureHistory> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = execution::authorize(&ctx, &execution, "read").await;
        settled_admitted(host, ctx, move |host, _| {
            authorized
                .and_then(|()| crate::runtime::execution::history(host, &execution, max_lines))
        })
        .await
    }
}

impl presentation_api::v1::PaneRuntimePresentationV1 for crate::PaneRuntimePlugin {
    async fn capabilities(&self, cx: &Call) -> Execution<PresentationCapabilities> {
        settled(self, cx, |_, _| {
            Ok(PresentationCapabilities {
                schema_version: 1,
                coherent_screen: true,
                canonical_resize: true,
            })
        })
        .await
    }

    async fn resize(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        _format: TerminalCaptureFormat,
        cols: u16,
        rows: u16,
    ) -> Execution<()> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = execution::authorize(&ctx, &execution, "pane.resize").await;
        settled_admitted(host, ctx, move |host, _| {
            authorized.and_then(|()| {
                crate::runtime::execution::resize_ordered(host, &execution, cols, rows)
            })
        })
        .await
    }

    async fn capture_events(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        format: TerminalCaptureFormat,
        offset: u64,
        max_bytes: u32,
    ) -> Recovery<TerminalEventBatch> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = spawn::authorize_session(&ctx, execution.session_id, "read").await;
        settled_admitted(host, ctx, move |host, _| {
            authorized.map_err(denied).and_then(|()| {
                crate::runtime::reservations::capture_events(
                    host, &execution, format, offset, max_bytes,
                )
            })
        })
        .await
    }

    async fn present(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
    ) -> Execution<TerminalExecutionScreen> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = execution::authorize(&ctx, &execution, "read").await;
        answered(
            settled_admitted(host, ctx, move |host, _| {
                pointer_grid::legacy(
                    authorized.and_then(|()| crate::runtime::execution::screen(host, &execution)),
                )
            })
            .await?,
        )
    }
}

type HumanInput<T> = author::Result<Result<T, HumanInputError>>;

impl human_input_api::v1::PaneRuntimeHumanInputV1 for crate::PaneRuntimePlugin {
    async fn capabilities(&self, cx: &Call) -> author::Result<HumanInputCapabilities> {
        settled(self, cx, |_, _| human_input::capabilities()).await
    }

    async fn open(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
    ) -> HumanInput<HumanInputStream> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = human_input::authorize(&ctx, &execution).await;
        settled_admitted(host, ctx, move |host, _| {
            authorized.and_then(|()| human_input::open(host, execution))
        })
        .await
    }

    async fn push(
        &self,
        cx: &Call,
        stream: HumanInputStream,
        sequence: u64,
        data: Vec<u8>,
    ) -> HumanInput<HumanInputAck> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = human_input::authorize(&ctx, &stream.execution).await;
        settled_admitted(host, ctx, move |host, ctx| {
            authorized.and_then(|()| human_input::push(host, ctx, &stream, sequence, data))
        })
        .await
    }

    async fn close(&self, cx: &Call, stream: HumanInputStream) -> HumanInput<()> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = human_input::authorize(&ctx, &stream.execution).await;
        settled_admitted(host, ctx, move |host, _| {
            authorized.and_then(|()| human_input::close(host, &stream))
        })
        .await
    }
}

type Spawn<T> = author::Result<Result<T, SpawnError>>;

impl spawn_api::v1::PaneRuntimeSpawnV1 for crate::PaneRuntimePlugin {
    async fn home_directory(&self, cx: &Call, session_id: Uuid) -> Spawn<String> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = spawn::authorize_read(&ctx, session_id).await;
        settled_admitted(host, ctx, move |_, _| {
            authorized.and_then(|()| spawn::home_directory())
        })
        .await
    }

    async fn capture_source(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> Spawn<SourceExecution> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = spawn::authorize_read(&ctx, session_id).await;
        settled_admitted(host, ctx, move |host, _| {
            authorized
                .and_then(|()| crate::runtime::capture_spawn_source(host, session_id, pane_id))
        })
        .await
    }

    async fn observe_directory(
        &self,
        cx: &Call,
        source: SourceExecution,
    ) -> Spawn<DirectoryObservation> {
        let (host, ctx) = self.admitted(cx).await?;
        let authorized = spawn::authorize_read(&ctx, source.session_id).await;
        settled_admitted(host, ctx, move |host, _| {
            authorized.and_then(|()| crate::runtime::observe_spawn_directory(host, &source))
        })
        .await
    }
}

/// Managed retirement is the local server launch policy's: a client
/// connection never configures or fences it.
fn local_launch_policy(cx: &Call) -> author::Result<()> {
    if cx.caller_client_id().is_some() {
        return Err(author::Error::failed(
            "managed retirement is owned by the local server launch policy",
        ));
    }
    Ok(())
}

impl recording_api::v1::PaneRuntimeRecordingV1 for crate::PaneRuntimePlugin {
    async fn record_layouts(&self, cx: &Call) -> author::Result<()> {
        settled(self, cx, |host, _| crate::runtime::record_layouts(host)).await
    }
}

type Readiness<T> = author::Result<Result<T, String>>;

impl readiness_api::v1::PaneRuntimeReadinessV1 for crate::PaneRuntimePlugin {
    async fn acquire_managed_preparation(
        &self,
        cx: &Call,
        instance: Uuid,
    ) -> Readiness<ManagedPreparationLease> {
        settled(self, cx, move |host, ctx| {
            crate::runtime::managed_idle::preparation(
                host,
                instance,
                ctx.caller_client_id,
                None,
                false,
            )
            .and_then(|lease| lease.ok_or_else(|| "preparation lease missing".into()))
        })
        .await
    }

    async fn renew_managed_preparation(
        &self,
        cx: &Call,
        instance: Uuid,
        lease_id: Uuid,
    ) -> Readiness<ManagedPreparationLease> {
        settled(self, cx, move |host, ctx| {
            crate::runtime::managed_idle::preparation(
                host,
                instance,
                ctx.caller_client_id,
                Some(lease_id),
                false,
            )
            .and_then(|lease| lease.ok_or_else(|| "preparation lease missing".into()))
        })
        .await
    }

    async fn release_managed_preparation(
        &self,
        cx: &Call,
        instance: Uuid,
        lease_id: Uuid,
    ) -> Readiness<()> {
        settled(self, cx, move |host, ctx| {
            crate::runtime::managed_idle::preparation(
                host,
                instance,
                ctx.caller_client_id,
                Some(lease_id),
                true,
            )
            .map(|_| ())
        })
        .await
    }

    async fn configure_managed_idle(
        &self,
        cx: &Call,
        instance: Uuid,
        grace_seconds: u64,
    ) -> Readiness<ManagedIdleStatus> {
        local_launch_policy(cx)?;
        settled(self, cx, move |host, _| {
            crate::runtime::managed_idle::configure(host, instance, grace_seconds)
        })
        .await
    }

    async fn managed_idle_status(&self, cx: &Call) -> Readiness<ManagedIdleStatus> {
        settled(self, cx, |host, _| {
            crate::runtime::managed_idle::inspect(host, None, false)
        })
        .await
    }

    async fn fence_managed_idle(&self, cx: &Call, instance: Uuid) -> Readiness<ManagedIdleStatus> {
        local_launch_policy(cx)?;
        settled(self, cx, move |host, _| {
            crate::runtime::managed_idle::inspect(host, Some(instance), true)
        })
        .await
    }

    async fn runtime_readiness(&self, cx: &Call) -> author::Result<RuntimeReadiness> {
        settled(self, cx, |host, _| crate::readiness::snapshot(host))
            .await?
            .map_err(author::Error::unavailable)
    }

    async fn fence_unhealthy(&self, cx: &Call, instance: Uuid) -> Readiness<RuntimeReadiness> {
        settled(self, cx, move |host, _| {
            crate::readiness::fence(host, instance)
        })
        .await
    }
}

/// The panes an observer follows, as the handlers take them.
fn observed(targets: Vec<ObservedPane>) -> Vec<ObservedPaneArg> {
    targets
        .into_iter()
        .map(|target| ObservedPaneArg {
            session_id: target.session_id,
            pane_id: target.pane_id,
        })
        .collect()
}

impl attach_state_api::v3::AttachRuntimeState for crate::PaneRuntimePlugin {
    async fn attach_history_slice_v1(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        pin_id: u64,
        capture_id: Uuid,
        line_index: u32,
        cell_offset: u32,
        max_columns: u32,
        max_text_bytes: u32,
    ) -> author::Result<Result<HistorySliceV1, HistoryFetchError>> {
        settled(self, cx, move |host, ctx| {
            attach_state::history_slice(
                host,
                &HistorySliceArgs {
                    session_id,
                    pane_id,
                    pin_id,
                    capture_id,
                    line_index,
                    cell_offset,
                    max_columns,
                    max_text_bytes,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_main_row_slice_v1(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        pin_id: u64,
        capture_id: Uuid,
        line_index: u32,
        cell_offset: u32,
        max_columns: u32,
        max_text_bytes: u32,
    ) -> author::Result<Result<HistorySliceV1, HistoryFetchError>> {
        settled(self, cx, move |host, ctx| {
            attach_state::main_row_slice(
                host,
                &HistorySliceArgs {
                    session_id,
                    pane_id,
                    pin_id,
                    capture_id,
                    line_index,
                    cell_offset,
                    max_columns,
                    max_text_bytes,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_history_capture_v1(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> AttachState<HistoryCaptureV1> {
        settled(self, cx, move |host, ctx| {
            attach_state::history_capture(
                host,
                &AttachPaneScrollbackPinArgs {
                    session_id,
                    pane_id,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_layout_state(&self, cx: &Call, session_id: Uuid) -> AttachState<AttachLayout> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_layout_state(host, &AttachLayoutArgs { session_id }, ctx)
        })
        .await
    }

    async fn attach_snapshot_state(
        &self,
        cx: &Call,
        session_id: Uuid,
        max_bytes_per_pane: u32,
    ) -> AttachState<AttachSnapshot> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_snapshot_state(
                host,
                &AttachSnapshotArgs {
                    session_id,
                    max_bytes_per_pane,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_pane_snapshot_state(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_bytes_per_pane: u32,
    ) -> AttachState<AttachPaneSnapshot> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_pane_snapshot_state(
                host,
                &AttachPaneSnapshotArgs {
                    session_id,
                    pane_ids,
                    max_bytes_per_pane,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_pane_output_batch(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_bytes: u32,
    ) -> AttachState<AttachPaneOutputBatch> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_pane_output_batch(
                host,
                &AttachPaneOutputBatchArgs {
                    session_id,
                    pane_ids,
                    max_bytes,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_pane_output_push(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_bytes: u32,
    ) -> AttachState<AttachPaneOutputPush> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_pane_output_push(
                host,
                &AttachPaneOutputPushArgs {
                    session_id,
                    pane_ids,
                    max_bytes,
                },
                ctx,
            )
        })
        .await
    }

    async fn pane_output_cursor_state(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        cursor: u64,
        max_bytes: u32,
    ) -> AttachState<PaneOutputCursorRead> {
        settled(self, cx, move |host, _| {
            attach_state::pane_output_cursor_state(
                host,
                &PaneOutputCursorArgs {
                    session_id,
                    pane_id,
                    cursor,
                    max_bytes,
                },
            )
        })
        .await
    }

    async fn attach_pane_grid_snapshot_state(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_rows_per_pane: u32,
    ) -> AttachState<AttachPaneGridSnapshot> {
        answered(
            settled(self, cx, move |host, ctx| {
                pointer_grid::legacy(attach_state::attach_pane_grid_snapshot_state(
                    host,
                    &AttachPaneGridSnapshotArgs {
                        session_id,
                        pane_ids,
                        max_rows_per_pane,
                    },
                    ctx,
                ))
            })
            .await?,
        )
    }

    async fn pane_grid_snapshot_state(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        max_rows: u32,
    ) -> AttachState<PaneGridSnapshot> {
        answered(
            settled(self, cx, move |host, _| {
                pointer_grid::legacy(attach_state::pane_grid_snapshot_state(
                    host,
                    &PaneGridSnapshotArgs {
                        session_id,
                        pane_id,
                        max_rows,
                    },
                ))
            })
            .await?,
        )
    }

    async fn attach_pane_grid_window_state(
        &self,
        cx: &Call,
        session_id: Uuid,
        windows: Vec<PaneGridWindowRequest>,
    ) -> AttachState<AttachPaneGridWindow> {
        answered(
            settled(self, cx, move |host, ctx| {
                pointer_grid::legacy(attach_state::attach_pane_grid_window_state(
                    host,
                    &AttachPaneGridWindowArgs {
                        session_id,
                        windows,
                    },
                    ctx,
                ))
            })
            .await?,
        )
    }

    async fn attach_pane_scrollback_pin(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> AttachState<PaneScrollbackPin> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_pane_scrollback_pin(
                host,
                &AttachPaneScrollbackPinArgs {
                    session_id,
                    pane_id,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_pane_scrollback_unpin(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        pin_id: u64,
    ) -> AttachState<PaneScrollbackUnpinAck> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_pane_scrollback_unpin(
                host,
                &AttachPaneScrollbackUnpinArgs {
                    session_id,
                    pane_id,
                    pin_id,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_pane_frames(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_history_lines: u32,
    ) -> AttachState<AttachPaneFrames> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_pane_frames(
                host,
                &AttachPaneFramesArgs {
                    session_id,
                    pane_ids,
                    max_history_lines,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_pane_frames_reset(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
    ) -> AttachState<AttachPaneFramesReset> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_pane_frames_reset(
                host,
                &AttachPaneFramesResetArgs {
                    session_id,
                    pane_ids,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_pane_frame_push(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_history_lines: u32,
    ) -> AttachState<AttachPaneOutputPush> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_pane_frame_push(
                host,
                &AttachPaneFramesArgs {
                    session_id,
                    pane_ids,
                    max_history_lines,
                },
                ctx,
            )
        })
        .await
    }

    async fn observe_pane_frames(
        &self,
        cx: &Call,
        client_id: Uuid,
        targets: Vec<ObservedPane>,
        max_history_lines: u32,
    ) -> AttachState<AttachPaneOutputPush> {
        settled(self, cx, move |host, ctx| {
            attach_state::observe_pane_frames(
                host,
                &ObservePaneFramesArgs {
                    client_id,
                    targets: observed(targets),
                    max_history_lines,
                },
                ctx,
            )
        })
        .await
    }

    async fn observe_pane_frames_reset(
        &self,
        cx: &Call,
        client_id: Uuid,
        targets: Vec<ObservedPane>,
    ) -> AttachState<AttachPaneFramesReset> {
        settled(self, cx, move |host, ctx| {
            attach_state::observe_pane_frames_reset(
                host,
                &ObservePaneFramesResetArgs {
                    client_id,
                    targets: observed(targets),
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_history_images_v1(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        pin_id: u64,
        capture_id: Uuid,
        width: u16,
        scrollback_offset: u32,
        rows: u16,
    ) -> AttachState<HistoryImagesV1> {
        settled(self, cx, move |host, ctx| {
            attach_state::history_images(
                host,
                &HistoryImagesArgs {
                    session_id,
                    pane_id,
                    pin_id,
                    capture_id,
                    width,
                    scrollback_offset,
                    rows,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_history_images_v2(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        pin_id: u64,
        capture_id: Uuid,
        width: u16,
        scrollback_offset: u32,
        rows: u16,
    ) -> AttachState<HistoryImagesV1> {
        settled(self, cx, move |host, ctx| {
            attach_state::history_images_reflowed(
                host,
                &HistoryImagesArgs {
                    session_id,
                    pane_id,
                    pin_id,
                    capture_id,
                    width,
                    scrollback_offset,
                    rows,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_history_images_v3(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        pin_id: u64,
        capture_id: Uuid,
        width: u16,
        line_index: u32,
        column: u32,
        rows: u16,
    ) -> AttachState<HistoryImagesV1> {
        settled(self, cx, move |host, ctx| {
            attach_state::history_images_anchored(
                host,
                &AnchoredHistoryImagesArgs {
                    session_id,
                    pane_id,
                    pin_id,
                    capture_id,
                    width,
                    line_index,
                    column,
                    rows,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_pane_images(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        since_sequences: Vec<u64>,
    ) -> AttachState<AttachPaneImages> {
        settled(self, cx, move |host, ctx| {
            attach_state::attach_pane_images(
                host,
                &AttachPaneImagesArgs {
                    session_id,
                    pane_ids,
                    since_sequences,
                },
                ctx,
            )
        })
        .await
    }
}
