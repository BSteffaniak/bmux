//! Generated providers for the recording contracts, backed by the activated
//! owner. Owner operations take locks, touch recording files and join writers,
//! so they run on the host's blocking pool; process orchestration is async and
//! runs under each call's own host authority.
use bmux_pane_runtime_plugin_api::{
    pane_runtime_environment_v1::EnvironmentEntry, pane_runtime_execution_v4 as pane,
    pane_runtime_human_input_v1 as human, pane_runtime_live_presentation_v1 as live,
    pane_runtime_presentation_v1 as presentation, pane_runtime_presentation_wait_v1 as wait,
};
use bmux_plugin_sdk::author::{self, Call};
use bmux_recording_plugin_api::recording_process_presentation_v1::RecordingProcessPresentationV1Service;
use bmux_recording_plugin_api::recording_process_v4::{self as process, RecordingProcessV4Service};
use bmux_recording_plugin_api::{
    recording_failure_events_v1 as failures, recording_types as types,
};
use switchy_uuid::Uuid;

use crate::declaration::provides;
use crate::{
    CutRequest, QueueCutRequest, RecordingOwner, RecordingPlugin, StartRequest,
    WriteCustomEventRequest, recording_error_message,
};

/// Have the pane runtime write what every session looks like now, which a
/// recording started inside existing sessions could not know otherwise. A
/// recording is as good as it can be without it, so a missing or refusing
/// pane runtime does not fail the start.
async fn record_initial_state(cx: &Call) {
    let Some(host) = cx.host() else {
        return;
    };
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(host);
    if let Err(error) =
        bmux_pane_runtime_plugin_api::pane_runtime_recording_v1::client::record_layouts(&mut client)
            .await
    {
        switchy_log::warn!(%error, "the recording does not know the layout it starts with");
    }
}

fn operation_failed(error: &bmux_error::Error) -> author::Error {
    author::Error::failed(format!("{error:#}"))
}

impl provides::recording_state::v1::RecordingState for RecordingPlugin {
    async fn status(&self, _cx: &Call) -> author::Result<types::RecordingStatus> {
        self.with_owner("recording-status", |owner| {
            owner.recording_status_generated()
        })
        .await
    }

    async fn list_recordings(&self, _cx: &Call) -> author::Result<Vec<types::RecordingSummary>> {
        self.with_owner("recording-list", RecordingOwner::recording_list_generated)
            .await
    }

    async fn rolling_status(&self, _cx: &Call) -> author::Result<types::RecordingRollingStatus> {
        self.with_owner("recording-rolling-status", |owner| {
            owner.recording_rolling_status_generated()
        })
        .await
    }

    async fn capture_targets(
        &self,
        _cx: &Call,
    ) -> author::Result<Vec<types::RecordingCaptureTarget>> {
        self.with_owner("recording-capture-targets", |owner| {
            owner.recording_capture_targets_generated()
        })
        .await
    }

    // Job state is in memory: the body awaits nothing, but generated
    // provider methods are `async fn` by signature.
    #[allow(clippy::unused_async_trait_impl)]
    async fn job_status(
        &self,
        _cx: &Call,
        job_id: Uuid,
    ) -> author::Result<Option<types::RecordingJob>> {
        self.active_owner()?
            .recording_job_status_generated(job_id)
            .map(Some)
            .map_err(author::Error::failed)
    }

    // Job state is in memory: the body awaits nothing, but generated
    // provider methods are `async fn` by signature.
    #[allow(clippy::unused_async_trait_impl)]
    async fn list_jobs(&self, _cx: &Call) -> author::Result<Vec<types::RecordingJob>> {
        Ok(self.active_owner()?.recording_list_jobs_generated())
    }
}

impl provides::recording_failures_v1::v1::RecordingFailuresV1 for RecordingPlugin {
    async fn list(&self, _cx: &Call) -> author::Result<Vec<failures::RecordingFailure>> {
        self.with_owner("recording-failures", RecordingOwner::handle_failures)
            .await
    }
}

impl provides::recording_commands::v3::RecordingCommands for RecordingPlugin {
    async fn start(
        &self,
        cx: &Call,
        session_id: Option<Uuid>,
        capture_input: bool,
        name: Option<String>,
        profile: Option<types::RecordingProfile>,
        event_kinds: Option<Vec<types::RecordingEventKind>>,
    ) -> author::Result<Result<types::RecordingSummary, types::RecordingError>> {
        let request = StartRequest {
            session_id,
            capture_input,
            name,
            profile,
            event_kinds,
        };
        let started = self
            .with_owner("recording-start", move |owner| {
                owner.recording_start_generated(request)
            })
            .await?;
        if started.is_ok() {
            record_initial_state(cx).await;
        }
        Ok(started)
    }

    async fn stop(
        &self,
        _cx: &Call,
        recording_id: Option<Uuid>,
    ) -> author::Result<Result<Uuid, types::RecordingError>> {
        self.with_owner("recording-stop", move |owner| {
            owner.recording_stop_generated(recording_id)
        })
        .await
    }

    async fn write_custom_event(
        &self,
        _cx: &Call,
        session_id: Option<Uuid>,
        pane_id: Option<Uuid>,
        source: String,
        name: String,
        payload: Vec<u8>,
    ) -> author::Result<Result<(), types::RecordingError>> {
        let request = WriteCustomEventRequest {
            session_id,
            pane_id,
            source,
            name,
            payload,
        };
        // The writer queue is bounded: a full queue blocks this call on the
        // blocking pool, which is the recording's backpressure.
        self.with_owner("recording-write-custom-event", move |owner| {
            owner.recording_write_custom_event_generated(request)
        })
        .await
    }

    async fn delete(
        &self,
        _cx: &Call,
        recording_id: Uuid,
    ) -> author::Result<Result<Uuid, types::RecordingError>> {
        self.with_owner("recording-delete", move |owner| {
            owner.recording_delete_generated(recording_id)
        })
        .await
    }

    async fn delete_all(&self, _cx: &Call) -> author::Result<u64> {
        self.with_owner("recording-delete-all", |owner| {
            owner.recording_delete_all_generated()
        })
        .await
    }

    async fn cut(
        &self,
        _cx: &Call,
        last_seconds: Option<u64>,
        name: Option<String>,
        start_epoch_ms: Option<u64>,
        end_epoch_ms: Option<u64>,
        without_input: Option<bool>,
    ) -> author::Result<Result<types::RecordingSummary, types::RecordingError>> {
        let request = CutRequest {
            last_seconds,
            name,
            start_epoch_ms,
            end_epoch_ms,
            without_input,
        };
        self.with_owner("recording-cut", move |owner| {
            owner.recording_cut_generated(request)
        })
        .await
    }

    async fn queue_cut(
        &self,
        _cx: &Call,
        last_seconds: Option<u64>,
        name: Option<String>,
        export_fps: Option<u32>,
        start_epoch_ms: Option<u64>,
        end_epoch_ms: Option<u64>,
        without_input: Option<bool>,
    ) -> author::Result<types::RecordingJob> {
        let request = QueueCutRequest {
            last_seconds,
            name,
            export_fps,
            start_epoch_ms,
            end_epoch_ms,
            without_input,
        };
        let owner = self.active_owner()?;
        // What the host produced before this call belongs to the cut.
        owner.flush_host_capture().await?;
        owner
            .recording_queue_cut_generated(request)
            .map_err(|error| author::Error::failed(recording_error_message(&error)))
    }

    async fn rolling_start(
        &self,
        cx: &Call,
        options: types::RecordingRollingStartOptions,
    ) -> author::Result<Result<types::RecordingSummary, types::RecordingError>> {
        let started = self
            .with_owner("recording-rolling-start", move |owner| {
                owner.recording_rolling_start_generated(options)
            })
            .await?;
        if started.is_ok() {
            record_initial_state(cx).await;
        }
        Ok(started)
    }

    async fn rolling_stop(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<Uuid, types::RecordingError>> {
        self.with_owner("recording-rolling-stop", |owner| {
            owner.recording_rolling_stop_generated()
        })
        .await
    }

    async fn rolling_clear(
        &self,
        cx: &Call,
        restart_if_active: bool,
    ) -> author::Result<types::RecordingRollingClearReport> {
        let report = self
            .with_owner("recording-rolling-clear", move |owner| {
                owner.recording_rolling_clear_generated(restart_if_active)
            })
            .await?;
        if report.restarted {
            record_initial_state(cx).await;
        }
        Ok(report)
    }

    async fn prune(&self, _cx: &Call, older_than_days: Option<u64>) -> author::Result<u64> {
        self.with_owner("recording-prune", move |owner| {
            owner.recording_prune_generated(older_than_days)
        })
        .await
    }
}

impl provides::recording_process_v4::v1::RecordingProcessV4 for RecordingPlugin {
    async fn start(
        &self,
        cx: &Call,
        run_id: Uuid,
        launch_mutation_id: Uuid,
        options: process::ProgramOptions,
        runtime_root: String,
    ) -> author::Result<Result<process::RunStatus, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::start(
            &service,
            run_id,
            launch_mutation_id,
            options,
            runtime_root,
        )
        .await)
    }

    async fn status(
        &self,
        cx: &Call,
        run_id: Uuid,
    ) -> author::Result<Result<process::RunStatus, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::status(&service, run_id).await)
    }

    async fn reconcile(
        &self,
        cx: &Call,
        run_id: Uuid,
    ) -> author::Result<Result<process::RunStatus, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::reconcile(&service, run_id).await)
    }

    async fn read(
        &self,
        cx: &Call,
        run_id: Uuid,
        since: u64,
        max_bytes: u32,
    ) -> author::Result<Result<process::OutputRead, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::read(&service, run_id, since, max_bytes).await)
    }

    async fn screen(
        &self,
        cx: &Call,
        run_id: Uuid,
    ) -> author::Result<Result<String, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::screen(&service, run_id).await)
    }

    async fn send(
        &self,
        cx: &Call,
        run_id: Uuid,
        data: Vec<u8>,
        mutation_id: Uuid,
    ) -> author::Result<Result<pane::TerminalInputReceipt, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::send(&service, run_id, data, mutation_id).await)
    }

    async fn input_receipt(
        &self,
        cx: &Call,
        run_id: Uuid,
        mutation_id: Uuid,
    ) -> author::Result<Result<pane::TerminalInputReceipt, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::input_receipt(&service, run_id, mutation_id).await)
    }

    async fn resolve(
        &self,
        cx: &Call,
        run_id: Uuid,
        mutation_id: Uuid,
        expected_revision: u64,
        action: pane::TerminalResolutionAction,
        input_mutation_id: Option<Uuid>,
        grace_ms: u32,
    ) -> author::Result<Result<pane::TerminalResolutionReceipt, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::resolve(
            &service,
            run_id,
            mutation_id,
            expected_revision,
            action,
            input_mutation_id,
            grace_ms,
        )
        .await)
    }

    async fn wait(
        &self,
        cx: &Call,
        run_id: Uuid,
        timeout_ms: u32,
    ) -> author::Result<Result<process::RunStatus, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::wait(&service, run_id, timeout_ms).await)
    }

    async fn terminate(
        &self,
        cx: &Call,
        run_id: Uuid,
        grace_ms: u32,
    ) -> author::Result<Result<process::RunStatus, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::terminate(&service, run_id, grace_ms).await)
    }

    async fn finish(
        &self,
        cx: &Call,
        run_id: Uuid,
        expected_revision: u64,
        terminate_running: bool,
    ) -> author::Result<Result<process::RunStatus, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessV4Service::finish(
            &service,
            run_id,
            expected_revision,
            terminate_running,
        )
        .await)
    }
}

impl provides::recording_process_presentation_v1::v1::RecordingProcessPresentationV1
    for RecordingPlugin
{
    async fn capabilities(
        &self,
        cx: &Call,
    ) -> author::Result<Result<presentation::PresentationCapabilities, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessPresentationV1Service::capabilities(&service).await)
    }

    async fn resize(
        &self,
        cx: &Call,
        run_id: Uuid,
        format: presentation::TerminalCaptureFormat,
        cols: u16,
        rows: u16,
    ) -> author::Result<Result<(), process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(
            RecordingProcessPresentationV1Service::resize(&service, run_id, format, cols, rows)
                .await,
        )
    }

    async fn present(
        &self,
        cx: &Call,
        run_id: Uuid,
    ) -> author::Result<Result<pane::TerminalExecutionScreen, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(RecordingProcessPresentationV1Service::present(&service, run_id).await)
    }
}

impl provides::recording_process_live_presentation_v1::v1::RecordingProcessLivePresentationV1
    for RecordingPlugin
{
    async fn capabilities(&self, cx: &Call) -> author::Result<live::LiveCapabilities> {
        let service = self.process(cx).await?;
        service
            .live_capabilities()
            .await
            .map_err(|error| operation_failed(&error))
    }

    async fn read(
        &self,
        cx: &Call,
        run_id: Uuid,
        after: Option<live::LiveCursor>,
        max_bytes: u32,
    ) -> author::Result<Result<Option<live::LiveFrame>, live::LiveError>> {
        let service = self.process(cx).await?;
        Ok(service.live_read(run_id, after, max_bytes).await)
    }

    async fn wait_present(
        &self,
        cx: &Call,
        run_id: Uuid,
        after: Option<live::LiveCursor>,
        timeout_ms: u32,
        max_bytes: u32,
    ) -> author::Result<Result<Option<live::LiveFrame>, live::LiveError>> {
        let service = self.process(cx).await?;
        Ok(service
            .live_wait_present(run_id, after, timeout_ms, max_bytes)
            .await)
    }
}

impl provides::recording_process_human_input_v1::v1::RecordingProcessHumanInputV1
    for RecordingPlugin
{
    async fn capabilities(&self, cx: &Call) -> author::Result<human::HumanInputCapabilities> {
        let service = self.process(cx).await?;
        service
            .human_capabilities()
            .await
            .map_err(|error| operation_failed(&error))
    }

    async fn open(
        &self,
        cx: &Call,
        run_id: Uuid,
    ) -> author::Result<Result<human::HumanInputStream, human::HumanInputError>> {
        let service = self.process(cx).await?;
        Ok(service.human_open(run_id).await)
    }

    async fn push(
        &self,
        cx: &Call,
        run_id: Uuid,
        stream: human::HumanInputStream,
        sequence: u64,
        data: Vec<u8>,
    ) -> author::Result<Result<human::HumanInputAck, human::HumanInputError>> {
        let service = self.process(cx).await?;
        Ok(service.human_push(run_id, stream, sequence, data).await)
    }

    async fn close(
        &self,
        cx: &Call,
        run_id: Uuid,
        stream: human::HumanInputStream,
    ) -> author::Result<Result<(), human::HumanInputError>> {
        let service = self.process(cx).await?;
        Ok(service.human_close(run_id, stream).await)
    }
}

impl provides::recording_process_capture_v1::v1::RecordingProcessCaptureV1 for RecordingPlugin {
    async fn warning(
        &self,
        cx: &Call,
        run_id: Uuid,
    ) -> author::Result<Result<Option<String>, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(service.capture_warning(run_id).await)
    }
}

impl provides::recording_process_presentation_wait_v1::v1::RecordingProcessPresentationWaitV1
    for RecordingPlugin
{
    async fn capabilities(&self, cx: &Call) -> author::Result<wait::WaitCapabilities> {
        let service = self.process(cx).await?;
        service
            .wait_capabilities()
            .await
            .map_err(|error| operation_failed(&error))
    }

    async fn wait_present(
        &self,
        cx: &Call,
        run_id: Uuid,
        after: Option<Vec<u8>>,
        timeout_ms: u32,
        max_bytes: u32,
    ) -> author::Result<Result<Option<wait::PresentationFrame>, wait::WaitError>> {
        let service = self.process(cx).await?;
        Ok(service
            .wait_present(run_id, after, timeout_ms, max_bytes)
            .await)
    }
}

impl provides::recording_process_environment_v1::v1::RecordingProcessEnvironmentV1
    for RecordingPlugin
{
    async fn capabilities(&self, cx: &Call) -> author::Result<u32> {
        let service = self.process(cx).await?;
        service
            .environment_capabilities()
            .await
            .map_err(|error| operation_failed(&error))
    }

    async fn start(
        &self,
        cx: &Call,
        launch_mutation_id: Uuid,
        options: process::ProgramOptions,
        environment: Vec<EnvironmentEntry>,
    ) -> author::Result<Result<process::RunStatus, process::ProcessError>> {
        let service = self.process(cx).await?;
        Ok(service
            .start_environment(launch_mutation_id, options, environment)
            .await
            .map_err(|error| process::ProcessError::OperationFailed {
                reason: error.to_string(),
            }))
    }
}
