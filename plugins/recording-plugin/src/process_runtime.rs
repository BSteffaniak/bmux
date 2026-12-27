//! Typed process orchestration. This module never owns a PTY engine.
use crate::process_dispatch::ProcessDispatchClient;
use bmux_error::{Context, Result, ensure};
use bmux_pane_runtime_plugin_api::{
    pane_runtime_capture_v1 as capture, pane_runtime_execution_v4 as pane,
};
use bmux_plugin_sdk::rt;
use bmux_recording_plugin_api::recording_process_v4 as process;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use switchy_thread::sync::{Arc, Mutex};
use switchy_uuid::Uuid;

use crate::process_store::ProcessStore;
// pane-runtime-execution-v4 durable capture rejects requests above 256 KiB.
// Keep repair and verification on the same bounded request path.
const CAPTURE_READ_MAX_BYTES: u32 = 262_144;
async fn capture_resume(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    cursor: pane::TerminalCaptureCursor,
) -> Result<pane::TerminalCaptureResponse> {
    pane::client::capture_resume(client, cursor, CAPTURE_READ_MAX_BYTES)
        .await?
        .map_err(|error| bmux_error::err!("canonical capture read: {error:?}"))
}
async fn reserve_program(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    environment: Option<
        Vec<bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry>,
    >,
    mutation: Uuid,
    options: pane::TerminalProgramOptions,
) -> bmux_plugin_sdk::TypedServiceClientResult<
    Result<pane::TerminalLaunchReservation, pane::TerminalRecoveryError>,
> {
    if let Some(environment) = environment {
        bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::client::reserve(
            client,
            mutation,
            options,
            environment,
        )
        .await
    } else {
        pane::client::reserve(client, mutation, options).await
    }
}
fn launch_intent(
    id: Uuid,
    mutation: Uuid,
    options: &process::ProgramOptions,
    root: &str,
    environment: Option<
        &[bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry],
    >,
) -> Result<Vec<u8>> {
    if environment.is_some() {
        Ok(switchy_digest::sha256(serde_json::to_vec(&(
            "complete-environment-v1",
            id,
            mutation,
            options,
            root,
            environment,
        ))?)
        .to_vec())
    } else {
        Ok(serde_json::to_vec(&(id, mutation, options, root))?)
    }
}

type Reply<'a, T> =
    Pin<Box<dyn std::future::Future<Output = Result<T, process::ProcessError>> + Send + 'a>>;

/// Process orchestration bound to one activation's directories. Each call
/// gets a [`ProcessService`] under that call's own host authority.
#[derive(Clone)]
pub(crate) struct ProcessBinding {
    root: PathBuf,
    runtime_root: String,
    isolated: bool,
    mutation: Arc<Mutex<()>>,
    manual: Arc<switchy_thread::sync::RwLock<crate::ManualRecordingRuntimeHandle>>,
    /// A dynamic activation's attachment to the host recording bridge.
    capture: Option<Arc<crate::host_capture::HostCapture>>,
}

impl ProcessBinding {
    pub(crate) fn new(
        root: PathBuf,
        runtime_root: String,
        isolated: bool,
        manual: Arc<switchy_thread::sync::RwLock<crate::ManualRecordingRuntimeHandle>>,
        capture: Option<Arc<crate::host_capture::HostCapture>>,
    ) -> Self {
        Self {
            root,
            runtime_root,
            isolated,
            mutation: Arc::new(Mutex::new(())),
            manual,
            capture,
        }
    }

    /// The service for one call, dispatching through that call's host port.
    pub(crate) fn service(&self, host: bmux_plugin_sdk::PluginHostServices) -> ProcessService {
        ProcessService {
            caller: ProcessCaller(host),
            root: self.root.clone(),
            runtime_root: self.runtime_root.clone(),
            isolated: self.isolated,
            mutation: Arc::clone(&self.mutation),
            manual: Arc::clone(&self.manual),
            capture: self.capture.clone(),
        }
    }
}

pub(crate) struct ProcessService {
    pub(super) caller: ProcessCaller,
    root: PathBuf,
    runtime_root: String,
    isolated: bool,
    mutation: Arc<Mutex<()>>,
    manual: Arc<switchy_thread::sync::RwLock<crate::ManualRecordingRuntimeHandle>>,
    capture: Option<Arc<crate::host_capture::HostCapture>>,
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct OriginalWriterClosure {
    version: u32,
    run_id: Uuid,
    recording_id: Uuid,
    execution: process::ExecutionRef,
    watermark: u64,
    manifest_hash: Vec<u8>,
    segments: Vec<(String, Vec<u8>)>,
}

fn closed_original_events(
    directory: &std::path::Path,
    value: &process::RunStatus,
    watermark: u64,
) -> Result<OriginalWriterClosure> {
    use std::io::Read;
    use switchy_digest::Sha256;
    let bytes = switchy_fs::sync::read(directory.join("manifest.json"))?;
    let manifest: crate::recording_runtime::Manifest = serde_json::from_slice(&bytes)?;
    ensure!(
        manifest.summary.id == value.recording_id && manifest.summary.ended_epoch_ms.is_some(),
        "original writer manifest is not closed for this recording"
    );
    let mut count = 0u64;
    let mut seq = 0u64;
    let mut timestamp = 0u64;
    let mut segments = Vec::new();
    for name in &manifest.summary.segments {
        ensure!(
            std::path::Path::new(name).components().count() == 1 && !name.starts_with('.'),
            "invalid original event segment"
        );
        let mut file = switchy_fs::sync::File::open(directory.join(name))?;
        let mut digest = Sha256::new();
        loop {
            let mut prefix = [0; 4];
            if file.read(&mut prefix[..1])? == 0 {
                break;
            }
            file.read_exact(&mut prefix[1..])?;
            let length = usize::try_from(u32::from_le_bytes(prefix))?;
            ensure!(
                length <= 16 * 1024 * 1024,
                "original event frame exceeds bounded limit"
            );
            let mut payload = vec![0; length];
            file.read_exact(&mut payload)?;
            let event: bmux_recording_protocol::RecordingEventEnvelope<
                bmux_ipc::Event,
                bmux_ipc::ErrorCode,
            > = bmux_codec::from_bytes(&payload)?;
            ensure!(
                event.seq == seq + 1 && event.mono_ns >= timestamp,
                "original event sequence/timing integrity failure"
            );
            seq = event.seq;
            timestamp = event.mono_ns;
            count += 1;
            digest.update(prefix);
            digest.update(payload);
        }
        segments.push((name.clone(), digest.finalize().to_vec()));
    }
    ensure!(
        count == manifest.summary.event_count,
        "original event count differs from closed manifest"
    );
    Ok(OriginalWriterClosure {
        version: 1,
        run_id: value.run_id,
        recording_id: value.recording_id,
        execution: value
            .execution
            .clone()
            .context("original closure lacks execution identity")?,
        watermark,
        manifest_hash: switchy_digest::sha256(bytes).to_vec(),
        segments,
    })
}

fn validate_projected_output(directory: &Path) -> Result<()> {
    use std::io::Read;
    let manifest: crate::recording_runtime::Manifest =
        serde_json::from_slice(&switchy_fs::sync::read(directory.join("manifest.json"))?)?;
    let mut projected = switchy_fs::sync::File::open(directory.join("output.live"))?;
    for name in &manifest.summary.segments {
        ensure!(
            Path::new(name).components().count() == 1 && !name.starts_with('.'),
            "invalid original event segment"
        );
        let mut segment = switchy_fs::sync::File::open(directory.join(name))?;
        loop {
            let mut prefix = [0; 4];
            if segment.read(&mut prefix[..1])? == 0 {
                break;
            }
            segment.read_exact(&mut prefix[1..])?;
            let length = usize::try_from(u32::from_le_bytes(prefix))?;
            ensure!(
                length <= 16 * 1024 * 1024,
                "original event frame exceeds bounded limit"
            );
            let mut bytes = vec![0; length];
            segment.read_exact(&mut bytes)?;
            let event: crate::process_artifacts::ProcessRecordingEvent =
                bmux_codec::from_bytes(&bytes)?;
            if event.kind == bmux_recording_protocol::RecordingEventKind::PaneOutputRaw
                && let bmux_recording_protocol::RecordingPayload::Bytes { data } = event.payload
            {
                let mut actual = vec![0; data.len()];
                projected.read_exact(&mut actual).context("recording raw boundary differs from execution authority: projected event stream truncated")?;
                ensure!(
                    actual == data,
                    "recording raw boundary differs from execution authority: projected event bytes differ"
                );
            }
        }
    }
    let mut extra = [0];
    ensure!(
        projected.read(&mut extra)? == 0,
        "recording raw boundary differs from execution authority: projected stream has extra bytes"
    );
    Ok(())
}

fn original_writer_closed(directory: &std::path::Path, value: &process::RunStatus) -> Result<bool> {
    let path = directory.join("original-writer-closure.json");
    if !crate::durable::exists(&path)? {
        return Ok(false);
    }
    let receipt: OriginalWriterClosure = serde_json::from_slice(&switchy_fs::sync::read(path)?)?;
    ensure!(
        receipt.version == 1,
        "unsupported original writer closure version"
    );
    ensure!(
        receipt.watermark == value.output_watermark,
        "original writer closure watermark mismatch"
    );
    ensure!(
        receipt == closed_original_events(directory, value, receipt.watermark)?,
        "original writer closure identity/event integrity mismatch"
    );
    Ok(true)
}

pub(crate) fn verified_launch_root(request: &str, owner: &str) -> Result<String> {
    // The admitted spelling is stable request identity; the filesystem locator
    // may have an alias (e.g. macOS /tmp). Verify the same existing owned root,
    // then retain the original owner spelling in the durable intent.
    let requested =
        switchy_fs::sync::canonicalize(request).context("resolving requested runtime root")?;
    let canonical_owner =
        switchy_fs::sync::canonicalize(owner).context("resolving owned runtime root")?;
    ensure!(
        requested == canonical_owner,
        "isolated runtime locator mismatch"
    );
    Ok(owner.to_owned())
}

/// The host authority one process call dispatches through.
#[derive(Clone)]
pub(super) struct ProcessCaller(pub(super) bmux_plugin_sdk::PluginHostServices);

impl ProcessCaller {
    pub(super) async fn call_service_async(
        &self,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        self.0.call_service_async(request).await
    }
}

impl ProcessService {
    async fn execution_status(
        &self,
        client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
        reference: pane::TerminalExecutionRef,
        wait: Option<u32>,
    ) -> Result<pane::TerminalExecutionStatus> {
        let result = match wait {
            Some(timeout) => pane::client::wait(client, reference, timeout).await?,
            None => pane::client::status(client, reference).await?,
        };
        result.map_err(|error| bmux_error::err!("execution status: {error:?}"))
    }
    async fn execution_screen(
        &self,
        client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
        reference: pane::TerminalExecutionRef,
    ) -> Result<String> {
        bmux_pane_runtime_plugin_api::pane_runtime_pointer_grid_v3::client::screen(
            client, 1, reference,
        )
        .await?
        .map(|value| value.text)
        .map_err(|error| bmux_error::err!("screen: {error:?}"))
    }
    async fn execution_terminate(
        &self,
        client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
        reference: pane::TerminalExecutionRef,
        grace: u32,
    ) -> Result<()> {
        pane::client::terminate(client, reference, grace)
            .await?
            .map_err(|error| bmux_error::err!("termination: {error:?}"))?;
        Ok(())
    }
    fn store(&self) -> Result<ProcessStore> {
        ProcessStore::new(&self.root)
    }

    fn require_isolation(&self) -> Result<()> {
        ensure!(
            self.isolated,
            "process operations require an explicitly dedicated isolated runtime"
        );
        Ok(())
    }

    pub(super) fn load(&self, id: Uuid) -> Result<process::RunStatus> {
        self.require_isolation()?;
        let value = ProcessStore::existing(&self.root).load(id)?;
        ensure!(
            value.runtime_root == self.runtime_root,
            "run belongs to a different isolated runtime"
        );
        Ok(value)
    }

    pub(crate) async fn human_capabilities(
        &self,
    ) -> Result<bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::HumanInputCapabilities>
    {
        let mut client = ProcessDispatchClient::new(&self.caller);
        Ok(
            bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::client::capabilities(
                &mut client,
            )
            .await?,
        )
    }

    fn human_reference(
        &self,
        run_id: Uuid,
    ) -> Result<
        pane::TerminalExecutionRef,
        bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::HumanInputError,
    > {
        self.load(run_id)
            .and_then(|value| execution(&value))
            .map_err(|error| {
                bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::HumanInputError::Closed {
                    reason: error.to_string(),
                }
            })
    }

    pub(crate) async fn human_open(
        &self,
        run_id: Uuid,
    ) -> Result<
        bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::HumanInputStream,
        bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::HumanInputError,
    > {
        use bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1 as human;
        let reference = self.human_reference(run_id)?;
        let mut client = ProcessDispatchClient::new(&self.caller);
        human::client::open(&mut client, reference)
            .await
            .map_err(|error| human::HumanInputError::Closed {
                reason: error.to_string(),
            })?
    }

    pub(crate) async fn human_push(
        &self,
        run_id: Uuid,
        stream: bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::HumanInputStream,
        sequence: u64,
        data: Vec<u8>,
    ) -> Result<
        bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::HumanInputAck,
        bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::HumanInputError,
    > {
        use bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1 as human;
        if self.human_reference(run_id)? != stream.execution {
            return Err(human::HumanInputError::Authority {
                error: pane::TerminalExecutionError::StaleExecution,
            });
        }
        let mut client = ProcessDispatchClient::new(&self.caller);
        human::client::push(&mut client, stream, sequence, data)
            .await
            .map_err(|error| human::HumanInputError::Uncertain {
                reason: error.to_string(),
            })?
    }

    pub(crate) async fn human_close(
        &self,
        run_id: Uuid,
        stream: bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::HumanInputStream,
    ) -> Result<(), bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::HumanInputError>
    {
        use bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1 as human;
        if self.human_reference(run_id)? != stream.execution {
            return Err(human::HumanInputError::Authority {
                error: pane::TerminalExecutionError::StaleExecution,
            });
        }
        let mut client = ProcessDispatchClient::new(&self.caller);
        human::client::close(&mut client, stream)
            .await
            .map_err(|error| human::HumanInputError::Closed {
                reason: error.to_string(),
            })?
    }

    pub(crate) async fn capture_warning(
        &self,
        run_id: Uuid,
    ) -> Result<Option<String>, process::ProcessError> {
        let value = self.load(run_id).map_err(failure)?;
        if value.capture_finalized {
            return Ok(finalized_warning(&value));
        }
        let Ok(reference) = execution(&value) else {
            return Ok(None);
        };
        let mut client = ProcessDispatchClient::new(&self.caller);
        Ok(capture_warning(&mut client, reference).await)
    }

    pub(crate) async fn wait_capabilities(
        &self,
    ) -> Result<bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::WaitCapabilities>
    {
        let mut client = ProcessDispatchClient::new(&self.caller);
        Ok(
            bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::client::capabilities(
                &mut client,
            )
            .await?,
        )
    }

    pub(crate) async fn wait_present(
        &self,
        run_id: Uuid,
        after: Option<Vec<u8>>,
        timeout_ms: u32,
        max_bytes: u32,
    ) -> Result<
        Option<bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::PresentationFrame>,
        bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::WaitError,
    > {
        use bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::WaitError;
        let unavailable = |error: bmux_error::Error| WaitError::Authority {
            error: pane::TerminalExecutionError::OperationFailed {
                reason: error.to_string(),
            },
        };
        // Resolve durable ownership only; never refresh capture/status in this lane.
        let value = self.load(run_id).map_err(unavailable)?;
        let reference = execution(&value).map_err(unavailable)?;
        let mut client = ProcessDispatchClient::new(&self.caller);
        let frame =
            bmux_pane_runtime_plugin_api::pane_runtime_pointer_grid_v3::client::wait_present(
                &mut client,
                1,
                reference.clone(),
                after,
                timeout_ms,
                max_bytes,
            )
            .await
            .map_err(|error| unavailable(error.into()))??;
        if frame
            .as_ref()
            .is_some_and(|frame| frame.screen.execution != reference)
        {
            return Err(WaitError::Authority {
                error: pane::TerminalExecutionError::StaleExecution,
            });
        }
        Ok(frame)
    }

    fn retain_launch_outcome(
        &self,
        id: Uuid,
        receipt: &pane::TerminalLaunchReceipt,
    ) -> Result<process::RunStatus> {
        let guard = self
            .mutation
            .lock()
            .map_err(|_| bmux_error::err!("process authority lock poisoned"))?;
        let store = self.store()?;
        let mut value = store.load(id)?;
        let previous = serde_json::to_vec(&value)?;
        if !value.capture_finalized {
            retain_incomplete_launch(&mut value, receipt);
        }
        if serde_json::to_vec(&value)? != previous {
            store.replace(value.revision, &mut value)?;
        }
        drop(guard);
        Ok(value)
    }

    /// Reconcile the durable launch before consulting transient process status.
    /// A retained uncertain launch never authorizes a new reservation or replay;
    /// callers retain it through `retain_incomplete_launch`.
    async fn reconcile_launch_authority(
        &self,
        client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
        value: &process::RunStatus,
    ) -> Result<pane::TerminalReconciliation> {
        let mut authority = pane::client::reconcile(client, execution(value)?)
            .await?
            .map_err(|error| bmux_error::err!("reconcile: {error:?}"))?;
        if matches!(authority.launch.phase, pane::TerminalLaunchPhase::Reserved) {
            let reservation = self.store()?.reservation(value.run_id)?;
            pane::client::launch(client, reservation)
                .await?
                .map_err(|error| bmux_error::err!("reserved launch: {error:?}"))?;
            authority = pane::client::reconcile(client, execution(value)?)
                .await?
                .map_err(|error| bmux_error::err!("reconcile: {error:?}"))?;
        }
        // Canonical recovery authority is meaningful even when no live process
        // exists. Persist it before querying transient status so NotFound cannot
        // erase the actual fenced launch/authorization failure.
        self.store()?.write_authority(value.run_id, &authority)?;
        Ok(authority)
    }

    async fn refresh(&self, id: Uuid) -> Result<process::RunStatus> {
        let mut value = self.load(id)?;
        if value.capture_finalized {
            let mut client = ProcessDispatchClient::new(&self.caller);
            return refresh_finalized_cleanup(&mut client, &self.store()?, &self.mutation, value)
                .await;
        }
        if value.execution.is_none() {
            let reservation = self.store()?.reservation(id).context("launch admission retained but reservation outcome unknown; recovery required; refusing relaunch")?;
            value.execution = Some(process::ExecutionRef {
                session_id: reservation.execution.session_id,
                pane_id: reservation.execution.pane_id,
                execution_token: reservation.execution.execution_token,
            });
            self.store()?.replace(value.revision, &mut value)?;
        }
        let mut client = ProcessDispatchClient::new(&self.caller);
        let authority = self.reconcile_launch_authority(&mut client, &value).await?;
        if retain_incomplete_launch(&mut value, &authority.launch) {
            return self.retain_launch_outcome(id, &authority.launch);
        }
        let capture_active = {
            let handle = self
                .manual
                .read()
                .map_err(|_| bmux_error::err!("manual recording handle poisoned"))?;
            let runtime = handle
                .0
                .lock()
                .map_err(|_| bmux_error::err!("manual recording runtime poisoned"))?;
            runtime.holds(value.recording_id)
        };
        let original_closed =
            original_writer_closed(&self.root.join(value.recording_id.to_string()), &value)?;
        if !capture_active && !original_closed {
            self.recover_raw(&value, &authority).await?;
        }
        let status = self
            .execution_status(&mut client, execution(&value)?, None)
            .await?;
        let guard = self
            .mutation
            .lock()
            .map_err(|_| bmux_error::err!("process authority lock poisoned"))?;
        let store = self.store()?;
        value = store.load(id)?;
        let previous = serde_json::to_vec(&value)?;
        if !value.capture_finalized {
            let revision = value.revision;
            let phase = match status.phase {
                pane::TerminalExecutionPhase::Running => process::RunPhase::Running,
                pane::TerminalExecutionPhase::Exited => process::RunPhase::Exited,
                pane::TerminalExecutionPhase::Failed => process::RunPhase::Failed,
            };
            value.phase = phase;
            value.exit_code = status.exit_code;
            value.target_exited = target_exit_observed(&status);
            value.terminal_session_ended = status.terminal_session_ended;
            value.capture_eof = authority.capture_complete || capture_settled(&status);
            value.recovery_required = authority.recovery_required;
            if !capture_active && !original_closed {
                value.timing_complete = false;
                value.recovery_required = true;
            }
            value.cleanup_complete = status.cleanup_complete;
            value.capture_watermark = authority.continuation_cursor.offset;
            value.output_drained = capture_settled(&status);
            value.output_watermark = status.output_watermark;
            if let Some(error) = status.error {
                value.errors.push(error);
            }
            if serde_json::to_vec(&value)? != previous {
                store.replace(revision, &mut value)?;
            }
        }
        drop(guard);
        Ok(value)
    }

    async fn recover_raw(
        &self,
        value: &process::RunStatus,
        authority: &pane::TerminalReconciliation,
    ) -> Result<()> {
        let store = self.store()?;
        let reservation = store.reservation(value.run_id)?;
        let mut cursor = store
            .capture_cursor(value.run_id)?
            .unwrap_or(reservation.initial_cursor);
        ensure!(
            cursor.offset <= authority.continuation_cursor.offset,
            "capture cursor beyond authority"
        );
        let mut client = ProcessDispatchClient::new(&self.caller);
        for _ in 0..64 {
            if cursor.offset == authority.continuation_cursor.offset {
                return Ok(());
            }
            let response = capture_resume(&mut client, cursor.clone()).await?;
            match response {
                pane::TerminalCaptureResponse::Batch { value: batch } => {
                    ensure!(
                        batch.cursor == cursor && batch.continuation.offset > cursor.offset,
                        "capture batch did not advance exact cursor"
                    );
                    store.commit_raw_batch(value.run_id, &batch)?;
                    cursor = batch.continuation;
                }
                pane::TerminalCaptureResponse::Gap { value: gap } => bmux_error::bail!(
                    "canonical capture gap: {}; requested={} oldest={}; cannot fabricate timing/events",
                    gap.reason,
                    gap.requested.offset,
                    gap.oldest.offset
                ),
            }
        }
        bmux_error::bail!(
            "raw recovery bounded batch budget exhausted; retry to continue committed cursor"
        )
    }

    async fn retry_launch(
        &self,
        id: Uuid,
        launch_mutation_id: Uuid,
        options: process::ProgramOptions,
        environment: Option<
            Vec<bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry>,
        >,
    ) -> Result<process::RunStatus> {
        let store = self.store()?;
        let mut existing = store.load(id).context("admitted launch has no committed run metadata; recovery required; refusing blind relaunch")?;
        if existing.execution.is_none() {
            let mut client = ProcessDispatchClient::new(&self.caller);
            // Reserve is idempotent against the exact persisted mutation/options;
            // it cannot spawn. Lost reserve replies recover the same identity.
            let reservation = reserve_program(
                &mut client,
                environment,
                launch_mutation_id,
                pane::TerminalProgramOptions {
                    program: options.program,
                    args: options.args,
                    cwd: options.cwd,
                    env: options.env,
                    cols: options.cols,
                    rows: options.rows,
                },
            )
            .await?
            .map_err(|error| bmux_error::err!("reserve reconciliation: {error:?}"))?;
            store.write_reservation(id, &reservation)?;
            existing.execution = Some(process::ExecutionRef {
                session_id: reservation.execution.session_id,
                pane_id: reservation.execution.pane_id,
                execution_token: reservation.execution.execution_token,
            });
            store.replace(existing.revision, &mut existing)?;
        }
        self.refresh(id).await
    }

    fn initial_status(
        id: Uuid,
        launch_mutation_id: Uuid,
        recording_id: Uuid,
        runtime_root: String,
    ) -> process::RunStatus {
        process::RunStatus {
            schema_version: 4,
            run_id: id,
            revision: 1,
            launch_mutation_id,
            recording_id,
            execution: None,
            runtime_root,
            phase: process::RunPhase::Starting,
            exit_code: None,
            target_exited: false,
            terminal_session_ended: false,
            capture_eof: false,
            capture_watermark: 0,
            recording_watermark: 0,
            durable_recording_complete: false,
            timing_complete: true,
            cleanup_complete: false,
            recovery_required: false,
            output_drained: false,
            output_watermark: 0,
            capture_finalized: false,
            errors: vec![],
        }
    }

    fn validate_options(options: &process::ProgramOptions) -> Result<()> {
        ensure!(
            !options.program.is_empty() && options.cols > 0 && options.rows > 0,
            "invalid program or viewport"
        );
        ensure!(
            u32::from(options.cols) * u32::from(options.rows) <= 262_144,
            "viewport exceeds bounded capture geometry"
        );
        ensure!(
            options.args.len() <= 4096 && options.env.len() <= 4096,
            "program options exceed bounds"
        );
        Ok(())
    }

    pub(crate) async fn environment_capabilities(&self) -> Result<u32> {
        let mut client = ProcessDispatchClient::new(&self.caller);
        Ok(
            bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::client::capabilities(
                &mut client,
            )
            .await?,
        )
    }
    pub(crate) async fn start_environment(
        &self,
        mutation: Uuid,
        options: process::ProgramOptions,
        environment: Vec<
            bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry,
        >,
    ) -> Result<process::RunStatus> {
        ensure!(
            self.environment_capabilities().await? == 2,
            "unsupported complete environment capability"
        );
        self.launch_environment(
            mutation,
            mutation,
            options,
            self.runtime_root.clone(),
            Some(environment),
        )
        .await
    }

    async fn launch(
        &self,
        id: Uuid,
        launch_mutation_id: Uuid,
        options: process::ProgramOptions,
        runtime_root: String,
    ) -> Result<process::RunStatus> {
        self.launch_environment(id, launch_mutation_id, options, runtime_root, None)
            .await
    }

    async fn launch_environment(
        &self,
        id: Uuid,
        launch_mutation_id: Uuid,
        options: process::ProgramOptions,
        runtime_root: String,
        environment: Option<
            Vec<bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry>,
        >,
    ) -> Result<process::RunStatus> {
        self.require_isolation()?;
        let runtime_root = verified_launch_root(&runtime_root, &self.runtime_root)?;
        Self::validate_options(&options)?;
        let store = self.store()?;
        let intent = launch_intent(
            id,
            launch_mutation_id,
            &options,
            &runtime_root,
            environment.as_deref(),
        )?;
        if store.admit_launch(id, launch_mutation_id, &intent)? {
            return self
                .retry_launch(id, launch_mutation_id, options, environment)
                .await;
        }
        let recording = self.prepare_capture(&options)?;
        let mut value = Self::initial_status(id, launch_mutation_id, recording.id, runtime_root);
        // Acknowledged metadata precedes launch; failure to persist prevents execution.
        if let Err(error) = self.store()?.create(&value) {
            let _ = stop_capture(&self.manual, recording.id);
            return Err(error);
        }
        let mut client = ProcessDispatchClient::new(&self.caller);
        let reservation = reserve_program(
            &mut client,
            environment,
            launch_mutation_id,
            pane::TerminalProgramOptions {
                program: options.program,
                args: options.args,
                cwd: options.cwd,
                env: options.env,
                cols: options.cols,
                rows: options.rows,
            },
        )
        .await?
        .map_err(|error| bmux_error::err!("reserve: {error:?}"))?;
        store.write_reservation(id, &reservation)?;
        value.execution = Some(process::ExecutionRef {
            session_id: reservation.execution.session_id,
            pane_id: reservation.execution.pane_id,
            execution_token: reservation.execution.execution_token,
        });
        store.replace(1, &mut value)?;
        let launched = pane::client::launch(&mut client, reservation).await;
        match launched {
            Ok(Ok(receipt)) => {
                let reference = receipt.reservation.execution.clone();
                value.execution = Some(process::ExecutionRef {
                    session_id: reference.session_id,
                    pane_id: reference.pane_id,
                    execution_token: reference.execution_token,
                });
                value.phase = process::RunPhase::Running;
                retain_incomplete_launch(&mut value, &receipt);
            }
            Err(error) => {
                value.phase = process::RunPhase::RecoveryRequired;
                value.recovery_required = true;
                value.errors.push(format!(
                    "native launch outcome uncertain; recovery required; refusing relaunch: {error}"
                ));
                let guard = self
                    .mutation
                    .lock()
                    .map_err(|_| bmux_error::err!("process authority lock poisoned"))?;
                self.store()?.replace(value.revision, &mut value)?;
                drop(guard);
                return Err(bmux_error::err!(
                    "native launch outcome uncertain; retained recording {}; recovery required",
                    value.recording_id
                ));
            }
            result => {
                value.phase = process::RunPhase::Failed;
                value
                    .errors
                    .push(format!("program launch failed: {result:?}"));
                match stop_capture(&self.manual, recording.id) {
                    Ok(()) => value.capture_finalized = true,
                    Err(error) => value.errors.push(error.to_string()),
                }
                value.output_drained = true;
            }
        }
        let guard = self
            .mutation
            .lock()
            .map_err(|_| bmux_error::err!("process authority lock poisoned"))?;
        let persisted = self.store()?.replace(value.revision, &mut value);
        drop(guard);
        persisted.context("launch outcome metadata could not commit; retained execution authority requires reconciliation, never implicit termination")?;
        Ok(value)
    }

    pub(crate) fn prepare_capture(
        &self,
        options: &process::ProgramOptions,
    ) -> Result<bmux_recording_protocol::RecordingSummary> {
        // Recording start is unfiltered and fully ready BEFORE invoking session creation.
        let recording = {
            let guard = self
                .mutation
                .lock()
                .map_err(|_| bmux_error::err!("process authority lock poisoned"))?;
            let handle =
                Some(Arc::clone(&self.manual)).context("manual recording runtime unavailable")?;
            let handle = handle
                .read()
                .map_err(|_| bmux_error::err!("recording handle poisoned"))?;
            let mut runtime = handle
                .0
                .lock()
                .map_err(|_| bmux_error::err!("recording runtime poisoned"))?;
            runtime.enable_process_capture();
            let summary = runtime.start(
                None,
                true,
                Some("process".into()),
                options.profile.into(),
                crate::commands::default_event_kinds_for_profile(options.profile, true)
                    .into_iter()
                    .map(Into::into)
                    .collect(),
            )?;
            drop(guard);
            summary
        };
        if let Err(error) = crate::durable::write_atomic(
            &Path::new(&recording.path).join("viewport.json"),
            &serde_json::to_vec(&(options.cols, options.rows))?,
        ) {
            let _ = stop_capture(&self.manual, recording.id);
            return Err(error);
        }
        Ok(recording)
    }

    async fn persist_ordered_capture(&self, value: &process::RunStatus) -> Result<()> {
        use bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1 as presentation;
        let directory = self.root.join(value.recording_id.to_string());
        if !crate::durable::exists(directory.join("capture-format.json"))? {
            return Ok(());
        }
        let format: presentation::TerminalCaptureFormat = serde_json::from_slice(
            &switchy_fs::sync::read(directory.join("capture-format.json"))?,
        )?;
        let reference = execution(value)?;
        let mut client = ProcessDispatchClient::new(&self.caller);
        let mut offset = 0;
        let mut bytes = Vec::new();
        loop {
            let batch = presentation::client::capture_events(
                &mut client,
                reference.clone(),
                format,
                offset,
                CAPTURE_READ_MAX_BYTES,
            )
            .await?
            .map_err(|error| bmux_error::err!("ordered capture: {error:?}"))?;
            ensure!(
                batch.execution == reference
                    && batch.offset == offset
                    && batch.continuation == offset + u64::try_from(batch.data.len())?,
                "ordered capture identity or cursor mismatch"
            );
            bytes.extend_from_slice(&batch.data);
            offset = batch.continuation;
            if batch.eof {
                break;
            }
            ensure!(!batch.data.is_empty(), "ordered capture EOF not committed");
        }
        crate::durable::write_atomic(&directory.join("capture.events"), &bytes)?;
        Ok(())
    }

    async fn persist_raw_source(&self, value: &process::RunStatus, watermark: u64) -> Result<()> {
        let mut client = ProcessDispatchClient::new(&self.caller);
        let bytes = collect_raw_source(&mut client, &execution(value)?, watermark).await?;
        let path = self
            .root
            .join(value.recording_id.to_string())
            .join("output.raw");
        if crate::durable::exists(&path)? {
            ensure!(
                switchy_fs::sync::read(&path)? == bytes,
                "persisted raw source differs from execution authority"
            );
        } else {
            crate::durable::write_atomic(&path, &bytes)?;
        }
        Ok(())
    }

    fn close_original_writer(&self, value: &process::RunStatus, watermark: u64) -> Result<()> {
        let directory = self.root.join(value.recording_id.to_string());
        let manifest: crate::recording_runtime::Manifest =
            serde_json::from_slice(&switchy_fs::sync::read(directory.join("manifest.json"))?)?;
        if manifest.summary.ended_epoch_ms.is_none() {
            stop_capture(&self.manual, value.recording_id)?;
            // Persist original writer disposition independently of derived raw
            // verification: a later repair must not lose genuine event timing.
            let closure = closed_original_events(&directory, value, watermark)?;
            crate::durable::write_atomic(
                &directory.join("original-writer-closure.json"),
                &serde_json::to_vec(&closure)?,
            )?;
        } else {
            ensure!(
                original_writer_closed(&directory, value)?,
                "original writer closure receipt unavailable; original timing cannot be inferred"
            );
        }
        Ok(())
    }

    async fn finish_capture(
        &self,
        id: Uuid,
        expected: u64,
        terminate_running: bool,
    ) -> Result<process::RunStatus> {
        let admitted = self.load(id)?;
        ensure!(admitted.revision == expected, "stale process run revision");
        let initial = self.refresh(id).await?;
        let expected = initial.revision;
        ensure!(
            initial.timing_complete,
            "raw-only recovery has no original timing/events; capture remains incomplete and GIF/full telemetry finalization is unavailable"
        );
        ensure!(initial.revision == expected, "stale process run revision");
        if initial.capture_finalized {
            return Ok(initial);
        }
        let mut client = ProcessDispatchClient::new(&self.caller);
        let status = self
            .execution_status(&mut client, execution(&initial)?, None)
            .await?;
        if matches!(status.phase, pane::TerminalExecutionPhase::Running) {
            ensure!(
                terminate_running,
                "process still running; explicit termination required"
            );
            self.execution_terminate(&mut client, execution(&initial)?, 1000)
                .await?;
        }
        let status = self
            .execution_status(&mut client, execution(&initial)?, Some(30_000))
            .await?;
        ensure!(
            !matches!(status.phase, pane::TerminalExecutionPhase::Running)
                && capture_settled(&status),
            "process exit and capture drain are not yet complete"
        );
        ensure!(
            status.error.is_none(),
            "execution capture failed: {:?}",
            status.error
        );
        // Without a whole source, there is nothing to check the recording's own events against.
        let whole = capture_is_whole(&mut client, &status).await?;
        let final_screen = self
            .execution_screen(&mut client, execution(&initial)?)
            .await?;
        // Every output event the host produced reaches the writer before it
        // closes, as it would through a direct sink.
        if let Some(capture) = &self.capture {
            capture
                .flush()
                .await
                .map_err(|error| bmux_error::err!("recording host capture: {error}"))?;
        }
        // Join the original writer before asynchronous independent spool verification;
        // never hold recording authority's mutex across a service round trip.
        self.close_original_writer(&initial, status.output_watermark)?;
        validate_projected_output(&self.root.join(initial.recording_id.to_string()))?;
        if whole {
            self.persist_raw_source(&initial, status.output_watermark)
                .await?;
            self.persist_ordered_capture(&initial).await?;
        }
        let guard = self
            .mutation
            .lock()
            .map_err(|_| bmux_error::err!("process authority lock poisoned"))?;
        let store = self.store()?;
        let mut value = store.load(id)?;
        ensure!(value.revision == expected, "stale process run revision");
        // Runtime stop joins the bounded writer and durably publishes its manifest.
        let directory = self.root.join(value.recording_id.to_string());
        let manifest: crate::recording_runtime::Manifest =
            serde_json::from_slice(&switchy_fs::sync::read(directory.join("manifest.json"))?)?;
        // Recovery after a durable writer stop but interrupted derived artifact publication.
        if manifest.summary.ended_epoch_ms.is_none()
            && let Err(error) = stop_capture(&self.manual, value.recording_id)
        {
            value.errors.push(error.to_string());
            store.replace(expected, &mut value)?;
            return Err(error);
        }
        // A drained PTY is not proof that canonical capture persisted every byte.
        // Stop joins the projected event writer; compare the independent raw copy with runtime authority
        // before acknowledging finalization, including interruption-recovery retries.
        ensure!(
            !whole
                || switchy_fs::sync::metadata(directory.join("output.raw"))?.len()
                    == status.output_watermark,
            "canonical capture does not match drained execution output watermark"
        );
        crate::durable::write_atomic(&directory.join("screen.txt"), final_screen.as_bytes())?;
        value.phase = process::RunPhase::Finalized;
        value.exit_code = status.exit_code;
        value.output_drained = true;
        value.output_watermark = status.output_watermark;
        value.capture_finalized = true;
        value.target_exited = true;
        value.terminal_session_ended = status.terminal_session_ended;
        value.capture_eof = status.output_drained;
        value.capture_watermark = status.output_watermark;
        value.recording_watermark = status.output_watermark;
        value.durable_recording_complete = whole;
        value.cleanup_complete = status.cleanup_complete;
        store.replace(expected, &mut value)?;
        drop(guard);
        Ok(value)
    }
}

/// Whether the terminal session ended and its capture with it, without an error. The capture
/// may still be incomplete: one past its limit dropped its oldest output.
fn capture_settled(status: &pane::TerminalExecutionStatus) -> bool {
    status.output_drained
        && status.terminal_session_ended
        && match status.capture_integrity {
            pane::TerminalCaptureIntegrity::Complete => true,
            pane::TerminalCaptureIntegrity::Incomplete => status.error.is_none(),
            pane::TerminalCaptureIntegrity::Capturing => false,
        }
}

/// Whether the capture of a finished run holds the whole output, rather than only its newest.
/// The answer is final: a capture that says it is incomplete must have dropped output.
async fn capture_is_whole(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    status: &pane::TerminalExecutionStatus,
) -> Result<bool> {
    if matches!(
        status.capture_integrity,
        pane::TerminalCaptureIntegrity::Complete
    ) {
        return Ok(true);
    }
    ensure!(
        capture_was_cut(client, status.execution.clone()).await?,
        "the output capture is incomplete although it dropped nothing; retry finish"
    );
    Ok(false)
}

/// Whether the capture passed its limit and dropped its oldest events.
async fn capture_was_cut(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    reference: pane::TerminalExecutionRef,
) -> Result<bool> {
    let extent = capture::client::extent(client, reference)
        .await?
        .map_err(|error| bmux_error::err!("capture extent: {error:?}"))?;
    Ok(is_cut(&extent))
}

/// What to tell the user of a capture near or past its limit.
async fn capture_warning(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    reference: pane::TerminalExecutionRef,
) -> Option<String> {
    let extent = match capture::client::extent(client, reference).await {
        Ok(Ok(extent)) => extent,
        Ok(Err(error)) => {
            switchy_log::debug!(?error, "capture extent unavailable");
            return None;
        }
        Err(error) => {
            switchy_log::debug!(%error, "capture extent unavailable");
            return None;
        }
    };
    describe_extent(&extent)
}

/// What to tell the user of a finalized run whose capture had dropped output.
pub(crate) fn finalized_warning(status: &process::RunStatus) -> Option<String> {
    finalized_incomplete(status).then(|| {
        "the output capture is incomplete: it passed its limit and dropped its oldest output; \
         raise execution.capture_limit_bytes of bmux.pane_runtime to keep more"
            .into()
    })
}

/// Whether the run finished with a capture that had dropped output.
const fn finalized_incomplete(status: &process::RunStatus) -> bool {
    matches!(status.phase, process::RunPhase::Finalized) && !status.durable_recording_complete
}

/// As the pane runtime decides it: what was dropped may be resizes alone, without output.
const fn is_cut(extent: &capture::CaptureExtent) -> bool {
    extent.oldest_offset > 0
}

fn describe_extent(extent: &capture::CaptureExtent) -> Option<String> {
    let limit = extent.limit_bytes;
    if is_cut(extent) {
        Some(format!(
            "the output capture is incomplete: it passed its limit of {limit} bytes and dropped \
             its oldest output; raise execution.capture_limit_bytes of bmux.pane_runtime to keep \
             more. The recording itself holds the whole run and keeps growing on disk"
        ))
    } else if extent.nearly_full {
        Some(format!(
            "the output capture is past three quarters of its limit of {limit} bytes; past the \
             limit it drops its oldest output and is incomplete"
        ))
    } else {
        None
    }
}

fn target_exit_observed(status: &pane::TerminalExecutionStatus) -> bool {
    matches!(status.phase, pane::TerminalExecutionPhase::Exited)
        || status.exit_code.is_some()
        || status.signal.is_some()
}

pub(crate) async fn refresh_finalized_cleanup(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    store: &ProcessStore,
    mutation: &Mutex<()>,
    value: process::RunStatus,
) -> Result<process::RunStatus> {
    // Finalized evidence remains authoritative and readable offline. Query only
    // this exact execution's cleanup receipt; never resume capture or relaunch.
    if value.execution.is_none() {
        return Ok(value);
    }
    let reference = execution(&value)?;
    let Ok(Ok(status)) = pane::client::status(client, reference.clone()).await else {
        // The owned endpoint may already have gone away after finalization.
        // Unavailability does not invalidate durable evidence or prove cleanup.
        return Ok(value);
    };
    ensure!(
        status.execution == reference,
        "cleanup execution identity mismatch"
    );
    let guard = mutation
        .lock()
        .map_err(|_| bmux_error::err!("process authority lock poisoned"))?;
    // Reload after the await so a concurrent refresh cannot overwrite a newer
    // revision. Finalized exit, bytes, timing and capture state are immutable here.
    let mut current = store.load(value.run_id)?;
    ensure!(current.capture_finalized, "finalized capture regressed");
    ensure!(
        execution(&current)? == reference,
        "cleanup execution identity changed"
    );
    if current.cleanup_complete != status.cleanup_complete {
        current.cleanup_complete = status.cleanup_complete;
        store.replace(current.revision, &mut current)?;
    }
    drop(guard);
    if current.cleanup_complete {
        retire_finished_launch(client, &reference).await;
    }
    Ok(current)
}

/// Release the pane runtime's durable launch authority once the recording is
/// finalized and the execution cleaned up; until then it blocks managed idle.
/// Best effort: a retired, unavailable or not-yet-retirable launch is left as is.
async fn retire_finished_launch(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    reference: &pane::TerminalExecutionRef,
) {
    let Ok(Ok(state)) = pane::client::reconcile(client, reference.clone()).await else {
        return;
    };
    if state.recovery_required || !matches!(state.launch.phase, pane::TerminalLaunchPhase::Exited) {
        return;
    }
    // A stable mutation id makes a retried retirement an idempotent replay.
    let mutation = Uuid::from_u128(reference.execution_token.as_u128() ^ RETIREMENT_MUTATION_SALT);
    match pane::client::retire(client, reference.clone(), mutation, state.launch.revision).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => switchy_log::debug!(?error, "finished launch not retired"),
        Err(error) => switchy_log::debug!(%error, "finished launch retirement unavailable"),
    }
}

const RETIREMENT_MUTATION_SALT: u128 = 0x7265_7469_7265_2d72_6563_6f72_6469_6e67;

fn execution(value: &process::RunStatus) -> Result<pane::TerminalExecutionRef> {
    let reference = value.execution.as_ref().context("run has no execution")?;
    Ok(pane::TerminalExecutionRef {
        session_id: reference.session_id,
        pane_id: reference.pane_id,
        execution_token: reference.execution_token,
    })
}

pub(crate) fn stop_capture(
    manual: &Arc<switchy_thread::sync::RwLock<crate::ManualRecordingRuntimeHandle>>,
    id: Uuid,
) -> Result<()> {
    let handle = Some(Arc::clone(manual)).context("manual recording runtime unavailable")?;
    let handle = handle
        .read()
        .map_err(|_| bmux_error::err!("recording handle poisoned"))?;
    handle
        .0
        .lock()
        .map_err(|_| bmux_error::err!("recording runtime poisoned"))?
        .stop(Some(id))?;
    Ok(())
}

fn capture_writer_ack(
    manual: &Arc<switchy_thread::sync::RwLock<crate::ManualRecordingRuntimeHandle>>,
    id: Uuid,
) -> Result<Option<crate::recording_runtime::writer_ack::WriterAck>> {
    let Some(handle) = Some(Arc::clone(manual)) else {
        return Ok(None);
    };
    let handle = handle
        .read()
        .map_err(|_| bmux_error::err!("recording handle poisoned"))?;
    let runtime = handle
        .0
        .lock()
        .map_err(|_| bmux_error::err!("recording runtime poisoned"))?;
    Ok(runtime.writer_ack(id))
}

fn failure(error: impl Into<bmux_error::Error>) -> process::ProcessError {
    process::ProcessError::OperationFailed {
        reason: error.into().to_string(),
    }
}

impl bmux_recording_plugin_api::recording_process_presentation_v1::RecordingProcessPresentationV1Service
    for ProcessService
{
    fn capabilities(&self) -> Reply<'_, bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::PresentationCapabilities> {
        Box::pin(async move {
            let mut client = ProcessDispatchClient::new(&self.caller);
            bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::client::capabilities(&mut client)
                .await.map_err(failure)?
                .map_err(|error| failure(bmux_error::err!("presentation negotiation: {error:?}")))
        })
    }
    fn resize(
        &self,
        run_id: Uuid,
        format: bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::TerminalCaptureFormat,
        cols: u16,
        rows: u16,
    ) -> Reply<'_, ()> {
        Box::pin(async move {
            let value = self.load(run_id).map_err(failure)?;
            let directory = self.root.join(value.recording_id.to_string());
            // Persist negotiated representation before the side effect. This is
            // selection metadata, never a second resize order or event journal.
            crate::durable::write_atomic(&directory.join("capture-format.json"), &serde_json::to_vec(&format).map_err(failure)?).map_err(failure)?;
            let mut client = ProcessDispatchClient::new(&self.caller);
            bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::client::resize(
                &mut client, execution(&value).map_err(failure)?, format, cols, rows,
            ).await.map_err(failure)?
                .map_err(|error| failure(bmux_error::err!("ordered resize: {error:?}")))
        })
    }
    fn present(&self, run_id: Uuid) -> Reply<'_, pane::TerminalExecutionScreen> {
        Box::pin(async move {
            // Durable run ownership is checked before dispatch. The pane service
            // independently authorizes read access and validates the exact token.
            let value = self.load(run_id).map_err(failure)?;
            let reference = execution(&value).map_err(failure)?;
            let mut client = ProcessDispatchClient::new(&self.caller);
            let screen = bmux_pane_runtime_plugin_api::pane_runtime_pointer_grid_v3::client::screen(
                &mut client,
                1,
                reference.clone(),
            )
            .await
            .map_err(failure)?
            .map_err(|error| failure(bmux_error::err!("presentation: {error:?}")))?;
            if screen.execution != reference {
                return Err(failure(bmux_error::err!("presentation execution mismatch")));
            }
            Ok(screen)
        })
    }
}

impl process::RecordingProcessV4Service for ProcessService {
    fn start(
        &self,
        run_id: Uuid,
        launch_mutation_id: Uuid,
        options: process::ProgramOptions,
        runtime_root: String,
    ) -> Reply<'_, process::RunStatus> {
        Box::pin(async move {
            self.launch(run_id, launch_mutation_id, options, runtime_root)
                .await
                .map_err(failure)
        })
    }
    fn status(&self, run_id: Uuid) -> Reply<'_, process::RunStatus> {
        Box::pin(async move { self.refresh(run_id).await.map_err(failure) })
    }
    fn read(&self, run_id: Uuid, since: u64, max_bytes: u32) -> Reply<'_, process::OutputRead> {
        Box::pin(async move {
            let value = self.refresh(run_id).await.map_err(failure)?;
            let directory = self.root.join(value.recording_id.to_string());
            if finalized_incomplete(&value) {
                return read_cut_output(&directory, &value, since, max_bytes).map_err(failure);
            }
            if value.capture_finalized {
                return read_output_through(
                    &directory,
                    &value,
                    since,
                    max_bytes,
                    Some(value.output_watermark),
                )
                .map_err(failure);
            }
            if let Some(ack) =
                capture_writer_ack(&self.manual, value.recording_id).map_err(failure)?
            {
                crate::recording_runtime::writer_ack::wait_for_watermark(
                    ack,
                    0,
                    rt::time::Instant::now() + std::time::Duration::from_secs(1),
                )
                .await
                .map_err(failure)?;
            }
            let mut client = ProcessDispatchClient::new(&self.caller);
            // The recording holds what the capture dropped: from here on, and once the run is
            // finalized, a cut run is read from it alone.
            if capture_was_cut(&mut client, execution(&value).map_err(failure)?)
                .await
                .map_err(failure)?
            {
                return read_cut_output(&directory, &value, since, max_bytes).map_err(failure);
            }
            ensure_read_limit(since, max_bytes, value.output_watermark).map_err(failure)?;
            let mut cursor = self
                .store()
                .map_err(failure)?
                .reservation(run_id)
                .map_err(failure)?
                .initial_cursor;
            cursor.offset = since;
            let response = pane::client::capture_resume(
                &mut client,
                cursor.clone(),
                max_bytes.min(CAPTURE_READ_MAX_BYTES),
            )
            .await
            .map_err(failure)?
            .map_err(|error| failure(bmux_error::err!("raw capture read: {error:?}")))?;
            match response {
                pane::TerminalCaptureResponse::Batch { value: batch } => {
                    validate_raw_batch(&cursor, &batch).map_err(failure)?;
                    let mut data = batch.data;
                    data.truncate(
                        usize::try_from(value.output_watermark - since).map_err(failure)?,
                    );
                    let next_cursor = since + u64::try_from(data.len()).map_err(failure)?;
                    Ok(process::OutputRead {
                        run_id,
                        since,
                        next_cursor,
                        data,
                        complete: value.output_drained && next_cursor == value.output_watermark,
                    })
                }
                // Dropped since it was asked above.
                pane::TerminalCaptureResponse::Gap { value: gap }
                    if gap.oldest.spool_generation == cursor.spool_generation =>
                {
                    read_cut_output(&directory, &value, since, max_bytes).map_err(failure)
                }
                pane::TerminalCaptureResponse::Gap { value: gap } => {
                    Err(failure(bmux_error::err!(
                        "canonical raw read GAP: {}; requested={since} oldest={}",
                        gap.reason,
                        gap.oldest.offset
                    )))
                }
            }
        })
    }
    fn screen(&self, run_id: Uuid) -> Reply<'_, String> {
        Box::pin(async move {
            let value = self.load(run_id).map_err(failure)?;
            let mut client = ProcessDispatchClient::new(&self.caller);
            self.execution_screen(&mut client, execution(&value).map_err(failure)?)
                .await
                .map_err(failure)
        })
    }
    fn reconcile(&self, run_id: Uuid) -> Reply<'_, process::RunStatus> {
        Box::pin(async move { self.refresh(run_id).await.map_err(failure) })
    }
    fn send(
        &self,
        run_id: Uuid,
        data: Vec<u8>,
        mutation_id: Uuid,
    ) -> Reply<'_, pane::TerminalInputReceipt> {
        Box::pin(async move {
            let value = self.load(run_id).map_err(failure)?;
            let replayed_input = self
                .store()
                .map_err(failure)?
                .admit_input(run_id, mutation_id, &data)
                .map_err(failure)?;
            if let Some(receipt) = self
                .store()
                .map_err(failure)?
                .input_receipt(run_id, mutation_id)
                .map_err(failure)?
            {
                return Ok(receipt);
            }
            let mut client = ProcessDispatchClient::new(&self.caller);
            // send_admitted validates exact-token launch/runtime/capture
            // authority at fresh-effect admission without durable refresh.
            // Mutation admission and uncertain receipts remain durable.
            self.store()
                .map_err(failure)?
                .admit_input(run_id, mutation_id, &data)
                .map_err(failure)?;
            let receipt = pane::client::send_admitted(
                &mut client,
                execution(&value).map_err(failure)?,
                mutation_id,
                data.clone(),
            )
            .await
            .map_err(failure)?
            .map_err(|error| match error {
                pane::TerminalRecoveryError::RecoveryRequired { reason } => {
                    process::ProcessError::RecoveryRequired { reason }
                }
                error => failure(bmux_error::err!("input admission: {error:?}")),
            })?;
            if matches!(receipt.phase, pane::TerminalInputPhase::Completed) {
                self.store()
                    .map_err(failure)?
                    .record_input_once(run_id, mutation_id, || {
                        ensure!(
                            !replayed_input,
                            "original input event timing unavailable; cannot invent recovery events"
                        );
                        let reference = execution(&value)?;
                        let handle = Some(Arc::clone(&self.manual)).context(
                            "input capture owner unavailable; cannot invent original timing",
                        )?;
                        let handle = handle
                            .read()
                            .map_err(|_| bmux_error::err!("recording handle poisoned"))?;
                        let runtime = handle
                            .0
                            .lock()
                            .map_err(|_| bmux_error::err!("recording runtime poisoned"))?;
                        ensure!(
                            runtime.holds(value.recording_id),
                            "input original capture owner unavailable"
                        );
                        runtime.record(
                            bmux_recording_protocol::RecordingEventKind::PaneInputRaw,
                            bmux_recording_protocol::RecordingPayload::Bytes { data: data.clone() },
                            bmux_recording_runtime::RecordMeta {
                                session_id: Some(reference.session_id),
                                pane_id: Some(reference.pane_id),
                                client_id: None,
                            },
                        )?;
                        Ok(())
                    })
                    .map_err(failure)?;
            }
            self.store()
                .map_err(failure)?
                .write_input_receipt(run_id, mutation_id, &receipt)
                .map_err(failure)?;
            Ok(receipt)
        })
    }
    fn input_receipt(
        &self,
        run_id: Uuid,
        mutation_id: Uuid,
    ) -> Reply<'_, pane::TerminalInputReceipt> {
        Box::pin(async move {
            let value = self.load(run_id).map_err(failure)?;
            let mut client = ProcessDispatchClient::new(&self.caller);
            pane::client::input_receipt(
                &mut client,
                execution(&value).map_err(failure)?,
                mutation_id,
            )
            .await
            .map_err(failure)?
            .map_err(|error| failure(bmux_error::err!("input receipt: {error:?}")))
        })
    }
    fn resolve(
        &self,
        run_id: Uuid,
        mutation_id: Uuid,
        expected_revision: u64,
        action: pane::TerminalResolutionAction,
        input_mutation_id: Option<Uuid>,
        grace_ms: u32,
    ) -> Reply<'_, pane::TerminalResolutionReceipt> {
        Box::pin(async move {
            let value = self.load(run_id).map_err(failure)?;
            let intent =
                serde_json::to_vec(&(expected_revision, &action, input_mutation_id, grace_ms))
                    .map_err(failure)?;
            self.store()
                .map_err(failure)?
                .admit_resolution(run_id, mutation_id, &intent)
                .map_err(failure)?;
            let mut client = ProcessDispatchClient::new(&self.caller);
            pane::client::resolve(
                &mut client,
                execution(&value).map_err(failure)?,
                mutation_id,
                expected_revision,
                action,
                input_mutation_id,
                grace_ms,
            )
            .await
            .map_err(failure)?
            .map_err(|error| failure(bmux_error::err!("resolution: {error:?}")))
        })
    }
    fn wait(&self, run_id: Uuid, timeout_ms: u32) -> Reply<'_, process::RunStatus> {
        Box::pin(async move {
            if timeout_ms > 30_000 {
                return Err(process::ProcessError::InvalidOptions {
                    reason: "wait exceeds 30 seconds".into(),
                });
            }
            let value = self.refresh(run_id).await.map_err(failure)?;
            if value.capture_finalized || value.recovery_required {
                return Ok(value);
            }
            let mut client = ProcessDispatchClient::new(&self.caller);
            self.execution_status(
                &mut client,
                execution(&value).map_err(failure)?,
                Some(timeout_ms),
            )
            .await
            .map_err(failure)?;
            self.refresh(run_id).await.map_err(failure)
        })
    }
    fn terminate(&self, run_id: Uuid, grace_ms: u32) -> Reply<'_, process::RunStatus> {
        Box::pin(async move {
            if grace_ms > 30_000 {
                return Err(process::ProcessError::InvalidOptions {
                    reason: "grace period exceeds 30 seconds".into(),
                });
            }
            let value = self.load(run_id).map_err(failure)?;
            if value.capture_finalized {
                return Ok(value);
            }
            let mut client = ProcessDispatchClient::new(&self.caller);
            self.execution_terminate(&mut client, execution(&value).map_err(failure)?, grace_ms)
                .await
                .map_err(failure)?;
            self.refresh(run_id).await.map_err(failure)
        })
    }
    fn finish(
        &self,
        run_id: Uuid,
        expected_revision: u64,
        terminate_running: bool,
    ) -> Reply<'_, process::RunStatus> {
        Box::pin(async move {
            self.finish_capture(run_id, expected_revision, terminate_running)
                .await
                .map_err(failure)
        })
    }
}

pub(crate) fn read_output(
    directory: &Path,
    status: &process::RunStatus,
    since: u64,
    max_bytes: u32,
) -> Result<process::OutputRead> {
    if finalized_incomplete(status) {
        return read_cut_output(directory, status, since, max_bytes);
    }
    read_output_through(directory, status, since, max_bytes, None)
}

/// Reads a run whose capture dropped output from the recording, which has all of it. The end
/// is an empty read that goes on where it began, never `complete`.
fn read_cut_output(
    directory: &Path,
    status: &process::RunStatus,
    since: u64,
    max_bytes: u32,
) -> Result<process::OutputRead> {
    let held = switchy_fs::sync::metadata(directory.join("output.live"))?.len();
    // The recording may be behind the capture, and lacks the queries bmux itself answered.
    ensure_read_limit(since, max_bytes, held.max(status.output_watermark))?;
    if since >= held {
        return Ok(process::OutputRead {
            run_id: status.run_id,
            since,
            next_cursor: since,
            data: Vec::new(),
            complete: false,
        });
    }
    let mut read = read_output_through(directory, status, since, max_bytes, Some(held))?;
    read.complete = false;
    Ok(read)
}

fn read_output_through(
    directory: &Path,
    status: &process::RunStatus,
    since: u64,
    max_bytes: u32,
    durable_end: Option<u64>,
) -> Result<process::OutputRead> {
    use std::io::{Read, Seek, SeekFrom};
    ensure!(
        max_bytes > 0 && max_bytes <= 1024 * 1024,
        "max-bytes must be 1..1048576"
    );
    let source =
        if status.capture_finalized && crate::durable::exists(directory.join("output.raw"))? {
            directory.join("output.raw")
        } else {
            directory.join("output.live")
        };
    let mut file = switchy_fs::sync::File::open(source)?;
    let length = file.metadata()?.len();
    ensure!(
        !status.output_drained || length <= status.output_watermark,
        "capture exceeds drained execution output watermark"
    );
    let end = durable_end.unwrap_or(length);
    ensure!(
        end <= length,
        "durable capture acknowledgment exceeds disk output"
    );
    ensure!(
        !status.output_drained || end <= status.output_watermark,
        "capture exceeds drained execution output watermark"
    );
    ensure!(since <= end, "cursor beyond captured output");
    file.seek(SeekFrom::Start(since))?;
    let count = u64::from(max_bytes).min(end - since);
    let mut data = vec![0; usize::try_from(count)?];
    file.read_exact(&mut data)?;
    Ok(process::OutputRead {
        run_id: status.run_id,
        since,
        next_cursor: since + count,
        data,
        complete: status.output_drained && since + count == end && end >= status.output_watermark,
    })
}

fn ensure_read_limit(since: u64, max_bytes: u32, watermark: u64) -> Result<()> {
    ensure!(
        max_bytes > 0 && max_bytes <= 1024 * 1024,
        "max-bytes must be 1..1048576"
    );
    ensure!(since <= watermark, "cursor beyond captured output");
    Ok(())
}

fn validate_raw_batch(
    cursor: &pane::TerminalCaptureCursor,
    batch: &pane::TerminalCaptureBatch,
) -> Result<()> {
    ensure!(
        batch.cursor == *cursor
            && batch.continuation.execution == cursor.execution
            && batch.continuation.spool_generation == cursor.spool_generation
            && cursor.offset.checked_add(u64::try_from(batch.data.len())?)
                == Some(batch.continuation.offset),
        "canonical raw verification identity/boundary mismatch"
    );
    Ok(())
}

/// The whole output of a finished run, from its capture's events. (Raw reads would decode the
/// events before their offset each time.)
async fn collect_raw_source(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    reference: &pane::TerminalExecutionRef,
    watermark: u64,
) -> Result<Vec<u8>> {
    let mut offset = 0;
    let mut framed = Vec::new();
    let mut bytes = Vec::new();
    loop {
        let part =
            capture::client::events(client, reference.clone(), offset, CAPTURE_READ_MAX_BYTES)
                .await?
                .map_err(|error| bmux_error::err!("canonical capture read: {error:?}"))?;
        ensure!(
            part.offset == offset,
            "canonical source verification GAP: requested={offset} oldest={}; cannot finalize \
             incomplete recording",
            part.offset
        );
        offset += u64::try_from(part.data.len())?;
        framed.extend_from_slice(&part.data);
        let taken = append_whole_events(&framed, &mut bytes)?;
        framed.drain(..taken);
        if part.extent.eof && offset == part.extent.end_offset {
            break;
        }
        ensure!(!part.data.is_empty(), "canonical source ended before EOF");
        rt::yield_now().await;
    }
    ensure!(
        framed.is_empty() && u64::try_from(bytes.len())? == watermark,
        "canonical raw verification boundary mismatch"
    );
    Ok(bytes)
}

/// Appends the output of the whole events that `framed` starts with, and returns their length.
fn append_whole_events(framed: &[u8], output: &mut Vec<u8>) -> Result<usize> {
    use bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::{
        TerminalCaptureEvent, TerminalCaptureEventKind,
    };
    let mut taken = 0;
    while let Some((prefix, rest)) = framed[taken..].split_first_chunk::<4>() {
        let length = usize::try_from(u32::from_le_bytes(*prefix))?;
        ensure!(length <= 65536, "canonical capture frame exceeds bound");
        let Some(event) = rest.get(..length) else {
            break;
        };
        let event: TerminalCaptureEvent = serde_json::from_slice(event)?;
        if let TerminalCaptureEventKind::Output { data } = event.event {
            output.extend_from_slice(&data);
        }
        taken += 4 + length;
    }
    Ok(taken)
}

/// A successful service envelope is not proof that a native target launched.
/// Keep the execution owner's durable failure/uncertainty instead of replacing
/// it with a secondary `NotFound` from a pane that was never published.
fn retain_incomplete_launch(
    value: &mut process::RunStatus,
    receipt: &pane::TerminalLaunchReceipt,
) -> bool {
    if matches!(
        receipt.phase,
        pane::TerminalLaunchPhase::Running | pane::TerminalLaunchPhase::Exited
    ) {
        return false;
    }
    if matches!(receipt.phase, pane::TerminalLaunchPhase::Retired)
        && let Some(reason) = receipt.error.as_deref()
    {
        // The pane runtime retired a launch that a previous server left
        // unfinished: its session was swept and its exit status is lost. That
        // is a terminal failure, not something a later recovery can resolve.
        value.phase = process::RunPhase::Failed;
        value.recovery_required = false;
        value.terminal_session_ended = true;
        value.cleanup_complete = receipt.cleanup_complete;
        let error = format!("native launch retired: {reason}");
        if !value.errors.contains(&error) {
            value.errors.push(error);
        }
        return true;
    }
    value.phase = process::RunPhase::RecoveryRequired;
    value.recovery_required = true;
    let error = format!(
        "native launch {:?}; recovery required; refusing relaunch: {}",
        receipt.phase,
        receipt
            .error
            .as_deref()
            .unwrap_or("no authoritative running execution")
    );
    if !value.errors.contains(&error) {
        value.errors.push(error);
    }
    // Neither launch retirement nor failed startup proves capture EOF, target
    // exit, or recording finalization. Those retain their independent authority.
    true
}

#[cfg(test)]
mod lifecycle_consumer_tests {
    use super::*;

    #[test]
    fn finalized_read_uses_raw_source_without_overwriting_projected_events() {
        let root = std::env::temp_dir().join(format!("bmux-raw-read-{}", Uuid::new_v4()));
        crate::durable::private_directory(&root).unwrap();
        let raw = b"\x1b[6nvisible";
        crate::durable::write_atomic(&root.join("output.raw"), raw).unwrap();
        crate::durable::write_atomic(&root.join("output.live"), b"visible").unwrap();
        let mut value = ProcessService::initial_status(
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            "/owned".into(),
        );
        value.capture_finalized = true;
        value.output_drained = true;
        value.output_watermark = u64::try_from(raw.len()).unwrap();
        let read = read_output(&root, &value, 0, 1024).unwrap();
        assert_eq!(read.data, raw);
        assert!(read.complete);
        assert_eq!(std::fs::read(root.join("output.live")).unwrap(), b"visible");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Serves a stored event stream, at most `max` bytes at a time.
    struct RawSourceClient {
        stream: Vec<u8>,
        oldest: usize,
        max: usize,
    }
    impl bmux_plugin_sdk::TypedDispatchClient for RawSourceClient {
        fn invoke_service_raw(
            &mut self,
            _capability: &str,
            _kind: bmux_ipc::InvokeServiceKind,
            _interface: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> impl std::future::Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>>
        {
            std::future::poll_fn(move |_| {
                assert_eq!(operation, "events");
                let request: capture::client::EventsRequest =
                    bmux_plugin_sdk::decode_service_message(&payload).unwrap();
                let start = usize::try_from(request.offset).unwrap().max(self.oldest);
                let end = self.stream.len().min(start + self.max);
                let response: Result<capture::CapturePart, pane::TerminalRecoveryError> =
                    Ok(capture::CapturePart {
                        extent: capture::CaptureExtent {
                            oldest_offset: self.oldest as u64,
                            end_offset: self.stream.len() as u64,
                            dropped_bytes: 0,
                            output_bytes: 0,
                            limit_bytes: 0,
                            nearly_full: false,
                            eof: true,
                        },
                        offset: start as u64,
                        data: self.stream[start..end].to_vec(),
                    });
                std::task::Poll::Ready(Ok(
                    bmux_plugin_sdk::encode_service_message(&response).unwrap()
                ))
            })
        }
    }

    /// Serves what a capture holds.
    struct ExtentClient(capture::CaptureExtent);
    impl bmux_plugin_sdk::TypedDispatchClient for ExtentClient {
        fn invoke_service_raw(
            &mut self,
            _capability: &str,
            _kind: bmux_ipc::InvokeServiceKind,
            _interface: &str,
            operation: &str,
            _payload: Vec<u8>,
        ) -> impl std::future::Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>>
        {
            std::future::poll_fn(move |_| {
                assert_eq!(operation, "extent");
                let response: Result<capture::CaptureExtent, pane::TerminalRecoveryError> =
                    Ok(self.0.clone());
                std::task::Poll::Ready(Ok(
                    bmux_plugin_sdk::encode_service_message(&response).unwrap()
                ))
            })
        }
    }

    #[switchy_async::test]
    async fn a_capture_that_dropped_only_resizes_can_finish_incomplete() {
        let status: pane::TerminalExecutionStatus = serde_json::from_value(serde_json::json!({
            "execution": {"session_id": Uuid::new_v4(), "pane_id": Uuid::new_v4(), "execution_token": Uuid::new_v4()},
            "phase": "exited", "lifecycle": "conventional_terminal_session",
            "session_end": "ended", "terminal_session_ended": true,
            "capture_integrity": "incomplete", "exit_code": 0, "signal": null,
            "output_drained": true, "output_watermark": 5, "cleanup_complete": true, "error": null
        }))
        .unwrap();
        let mut extent = capture::CaptureExtent {
            oldest_offset: 32768,
            end_offset: 32800,
            dropped_bytes: 0,
            output_bytes: 5,
            limit_bytes: 65536,
            nearly_full: true,
            eof: true,
        };
        let whole = capture_is_whole(&mut ExtentClient(extent.clone()), &status).await;
        assert!(!whole.unwrap());
        assert!(describe_extent(&extent).unwrap().contains("incomplete"));
        extent.oldest_offset = 0;
        let whole = capture_is_whole(&mut ExtentClient(extent), &status).await;
        assert!(whole.is_err(), "nothing was dropped");
    }

    #[switchy_async::test]
    async fn raw_source_is_the_whole_output_or_an_error() {
        use bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::{
            TerminalCaptureEvent, TerminalCaptureEventKind,
        };
        let reference = pane::TerminalExecutionRef {
            session_id: Uuid::new_v4(),
            pane_id: Uuid::new_v4(),
            execution_token: Uuid::new_v4(),
        };
        let raw = b"\x1b[6nvisible target output";
        let mut stream = Vec::new();
        for event in [
            TerminalCaptureEventKind::Output {
                data: raw[..6].to_vec(),
            },
            TerminalCaptureEventKind::Resize { cols: 80, rows: 24 },
            TerminalCaptureEventKind::Output {
                data: raw[6..].to_vec(),
            },
        ] {
            let bytes = serde_json::to_vec(&TerminalCaptureEvent { mono_ns: 0, event }).unwrap();
            stream.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
            stream.extend_from_slice(&bytes);
        }
        let client = |stream: &[u8], oldest, max| RawSourceClient {
            stream: stream.to_vec(),
            oldest,
            max,
        };
        let length = raw.len() as u64;
        // Events split anywhere between parts.
        for max in [1, 7, stream.len()] {
            let read = collect_raw_source(&mut client(&stream, 0, max), &reference, length).await;
            assert_eq!(read.unwrap(), raw, "parts of {max}");
        }
        let cut = &stream[..stream.len() - 1];
        for (what, mut refused, watermark) in [
            ("wrong length", client(&stream, 0, 64), length - 1),
            ("dropped output", client(&stream, 4, 64), length),
            ("unfinished event", client(cut, 0, 64), length),
        ] {
            let read = collect_raw_source(&mut refused, &reference, watermark).await;
            assert!(read.is_err(), "{what}");
        }
    }

    #[test]
    fn uncertain_native_launch_retains_startup_error_without_claiming_completion() {
        let mut value = ProcessService::initial_status(
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            "/owned/runtime".into(),
        );
        let receipt: pane::TerminalLaunchReceipt = serde_json::from_value(serde_json::json!({
            "reservation": {
                "execution": {"session_id": Uuid::new_v4(), "pane_id": Uuid::new_v4(), "execution_token": Uuid::new_v4()},
                "launch_mutation_id": value.launch_mutation_id, "revision": 1,
                "options": {"program": "cmd.exe", "args": [], "cwd": null, "env": {}, "cols": 80, "rows": 24},
                "initial_cursor": {"execution": {"session_id": Uuid::new_v4(), "pane_id": Uuid::new_v4(), "execution_token": Uuid::new_v4()}, "spool_generation": Uuid::new_v4(), "offset": 0}
            },
            "phase": "uncertain", "revision": 3, "exit_code": null, "exit_signal": null,
            "cleanup_complete": false,
            "error": "program startup timed out; unpublished pane cleanup timed out"
        })).unwrap();
        assert!(retain_incomplete_launch(&mut value, &receipt));
        assert!(matches!(value.phase, process::RunPhase::RecoveryRequired));
        assert!(value.recovery_required);
        assert!(value.errors[0].contains("program startup timed out"));
        assert!(value.errors[0].contains("unpublished pane cleanup timed out"));
        assert!(
            !value.target_exited
                && !value.capture_eof
                && !value.capture_finalized
                && !value.cleanup_complete
        );
        assert!(retain_incomplete_launch(&mut value, &receipt));
        assert_eq!(
            value.errors.len(),
            1,
            "reconciliation must not duplicate diagnostics"
        );
        for phase in [
            pane::TerminalLaunchPhase::Reserved,
            pane::TerminalLaunchPhase::Launching,
            pane::TerminalLaunchPhase::Failed,
        ] {
            let mut receipt = receipt.clone();
            receipt.phase = phase;
            let mut observed = value.clone();
            assert!(retain_incomplete_launch(&mut observed, &receipt));
            assert!(matches!(
                observed.phase,
                process::RunPhase::RecoveryRequired
            ));
            assert!(observed.recovery_required);
            assert!(
                !observed.target_exited
                    && !observed.capture_finalized
                    && !observed.cleanup_complete
            );
        }
        for phase in [
            pane::TerminalLaunchPhase::Running,
            pane::TerminalLaunchPhase::Exited,
        ] {
            let mut receipt = receipt.clone();
            receipt.phase = phase;
            assert!(!retain_incomplete_launch(&mut value, &receipt));
        }
    }

    #[test]
    fn launch_retired_after_a_server_crash_is_a_terminal_failure() {
        let mut value = ProcessService::initial_status(
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            "/owned/runtime".into(),
        );
        let reason = "server stopped before the execution ended; exit status lost";
        let receipt: pane::TerminalLaunchReceipt = serde_json::from_value(serde_json::json!({
            "reservation": {
                "execution": {"session_id": Uuid::new_v4(), "pane_id": Uuid::new_v4(), "execution_token": Uuid::new_v4()},
                "launch_mutation_id": value.launch_mutation_id, "revision": 1,
                "options": {"program": "/bin/sh", "args": [], "cwd": null, "env": {}, "cols": 80, "rows": 24},
                "initial_cursor": {"execution": {"session_id": Uuid::new_v4(), "pane_id": Uuid::new_v4(), "execution_token": Uuid::new_v4()}, "spool_generation": Uuid::new_v4(), "offset": 0}
            },
            "phase": "retired", "revision": 4, "exit_code": null, "exit_signal": null,
            "cleanup_complete": true, "error": reason
        })).unwrap();
        assert!(retain_incomplete_launch(&mut value, &receipt));
        assert!(matches!(value.phase, process::RunPhase::Failed));
        assert!(!value.recovery_required);
        assert!(value.terminal_session_ended && value.cleanup_complete);
        assert!(value.exit_code.is_none() && !value.capture_finalized);
        assert!(value.errors[0].contains(reason));
        // Retirement without an error is never produced by crash recovery and
        // still needs explicit recovery.
        let mut clean = receipt;
        clean.error = None;
        let mut observed = ProcessService::initial_status(
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            "/owned/runtime".into(),
        );
        assert!(retain_incomplete_launch(&mut observed, &clean));
        assert!(matches!(
            observed.phase,
            process::RunPhase::RecoveryRequired
        ));
    }

    fn execution_status(phase: pane::TerminalExecutionPhase) -> pane::TerminalExecutionStatus {
        pane::TerminalExecutionStatus {
            execution: pane::TerminalExecutionRef {
                session_id: Uuid::new_v4(),
                pane_id: Uuid::new_v4(),
                execution_token: Uuid::new_v4(),
            },
            lifecycle: pane::TerminalLifecycle::ConventionalTerminalSession,
            phase,
            session_end: pane::TerminalSessionEnd::Ended,
            terminal_session_ended: true,
            capture_integrity: pane::TerminalCaptureIntegrity::Capturing,
            exit_code: None,
            signal: None,
            output_drained: false,
            output_watermark: 0,
            cleanup_complete: false,
            error: Some("cleanup failed without target outcome".into()),
        }
    }

    #[test]
    fn failed_execution_requires_observed_exit_or_signal() {
        let mut status = execution_status(pane::TerminalExecutionPhase::Failed);
        assert!(!target_exit_observed(&status));
        status.exit_code = Some(7);
        assert!(target_exit_observed(&status));
        status.exit_code = None;
        status.signal = Some("SIGTERM".into());
        assert!(target_exit_observed(&status));
        status.signal = None;
        status.phase = pane::TerminalExecutionPhase::Exited;
        assert!(target_exit_observed(&status));
        status.phase = pane::TerminalExecutionPhase::Running;
        assert!(!target_exit_observed(&status));
    }

    struct CleanupClient {
        expected: pane::TerminalExecutionRef,
        response: Option<Result<pane::TerminalExecutionStatus, pane::TerminalExecutionError>>,
        calls: usize,
    }

    impl bmux_plugin_sdk::TypedDispatchClient for CleanupClient {
        fn invoke_service_raw(
            &mut self,
            _capability: &str,
            _kind: bmux_ipc::InvokeServiceKind,
            _interface: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> impl std::future::Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>>
        {
            let mut payload = Some(payload);
            std::future::poll_fn(move |_| {
                let payload = payload.take().expect("transport polled after completion");
                std::task::Poll::Ready((|| {
                    if operation == "reconcile" {
                        // Read-only launch inspection before best-effort
                        // retirement; an absent endpoint skips retirement.
                        return Err(bmux_plugin_sdk::TypedDispatchClientError::transport(
                            "pane-runtime-execution-v4",
                            operation,
                            "owned endpoint absent",
                        ));
                    }
                    assert_eq!(operation, "status", "must not reopen capture or launch");
                    let request = bmux_plugin_sdk::decode_service_message::<
                        pane::client::StatusRequest,
                    >(&payload)
                    .unwrap();
                    assert_eq!(request.execution, self.expected);
                    self.calls += 1;
                    let Some(response) = &self.response else {
                        return Err(bmux_plugin_sdk::TypedDispatchClientError::transport(
                            "pane-runtime-execution-v4",
                            operation,
                            "owned endpoint absent",
                        ));
                    };
                    Ok(bmux_plugin_sdk::encode_service_message(response).unwrap())
                })())
            })
        }
    }

    fn finalized_status(reference: &pane::TerminalExecutionRef) -> process::RunStatus {
        let mut value = ProcessService::initial_status(
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            "/owned/runtime".into(),
        );
        value.execution = Some(process::ExecutionRef {
            session_id: reference.session_id,
            pane_id: reference.pane_id,
            execution_token: reference.execution_token,
        });
        value.phase = process::RunPhase::Finalized;
        value.exit_code = Some(7);
        value.target_exited = true;
        value.terminal_session_ended = true;
        value.capture_eof = true;
        value.output_drained = true;
        value.capture_finalized = true;
        value.durable_recording_complete = true;
        value.output_watermark = 123;
        value.capture_watermark = 123;
        value.recording_watermark = 123;
        value
    }

    fn fixture(value: &process::RunStatus) -> (PathBuf, ProcessStore) {
        let root = std::env::temp_dir().join(format!("bmux-finalized-cleanup-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = ProcessStore::new(&root).unwrap();
        store.create(value).unwrap();
        (root, store)
    }

    #[switchy_async::test]
    async fn finalized_refresh_updates_only_cleanup_and_is_idempotent() {
        // Contradictory live exit/capture fields must never replace finalized evidence.
        let mut status = execution_status(pane::TerminalExecutionPhase::Failed);
        status.cleanup_complete = true;
        let original = finalized_status(&status.execution);
        let (root, store) = fixture(&original);
        let mutation = Mutex::new(());
        let mut client = CleanupClient {
            expected: status.execution.clone(),
            response: Some(Ok(status)),
            calls: 0,
        };
        let refreshed = refresh_finalized_cleanup(&mut client, &store, &mutation, original.clone())
            .await
            .unwrap();
        let mut expected = original.clone();
        expected.cleanup_complete = true;
        expected.revision += 1;
        assert_eq!(
            serde_json::to_value(&refreshed).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(
            serde_json::to_value(store.load(expected.run_id).unwrap()).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        // A caller holding the old revision must reload rather than overwrite it.
        let repeated = refresh_finalized_cleanup(&mut client, &store, &mutation, original)
            .await
            .unwrap();
        assert_eq!(repeated.revision, expected.revision);
        assert_eq!(client.calls, 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[switchy_async::test]
    async fn finalized_refresh_preserves_offline_status_when_endpoint_absent() {
        let status = execution_status(pane::TerminalExecutionPhase::Exited);
        let original = finalized_status(&status.execution);
        let (root, store) = fixture(&original);
        let mutation = Mutex::new(());
        let mut client = CleanupClient {
            expected: status.execution,
            response: None,
            calls: 0,
        };
        // Both transport absence and an unavailable exact execution preserve evidence.
        for response in [
            None,
            Some(Err(pane::TerminalExecutionError::NotFound)),
            Some(Err(pane::TerminalExecutionError::Unavailable)),
        ] {
            client.response = response;
            let refreshed =
                refresh_finalized_cleanup(&mut client, &store, &mutation, original.clone())
                    .await
                    .unwrap();
            assert_eq!(
                serde_json::to_value(refreshed).unwrap(),
                serde_json::to_value(&original).unwrap()
            );
        }
        assert_eq!(
            store.load(original.run_id).unwrap().revision,
            original.revision
        );
        assert_eq!(client.calls, 3);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[switchy_async::test]
    async fn finalized_refresh_without_execution_does_not_dispatch() {
        let status = execution_status(pane::TerminalExecutionPhase::Exited);
        let mut original = finalized_status(&status.execution);
        original.execution = None;
        let (root, store) = fixture(&original);
        let mut client = CleanupClient {
            expected: status.execution,
            response: None,
            calls: 0,
        };
        let mutation = Mutex::new(());
        let refreshed = refresh_finalized_cleanup(&mut client, &store, &mutation, original.clone())
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(refreshed).unwrap(),
            serde_json::to_value(original).unwrap()
        );
        assert_eq!(client.calls, 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[switchy_async::test]
    async fn finalized_refresh_rejects_wrong_execution_without_mutation() {
        let status = execution_status(pane::TerminalExecutionPhase::Exited);
        let original = finalized_status(&status.execution);
        let (root, store) = fixture(&original);
        let mut wrong = status.clone();
        wrong.execution.execution_token = Uuid::new_v4();
        wrong.cleanup_complete = true;
        let mut client = CleanupClient {
            expected: status.execution,
            response: Some(Ok(wrong)),
            calls: 0,
        };
        let mutation = Mutex::new(());
        assert!(
            refresh_finalized_cleanup(&mut client, &store, &mutation, original.clone())
                .await
                .is_err()
        );
        assert_eq!(
            serde_json::to_value(store.load(original.run_id).unwrap()).unwrap(),
            serde_json::to_value(original).unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
include!("process_read_tests.rs");
