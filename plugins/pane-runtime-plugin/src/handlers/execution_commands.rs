//! The generated `pane-runtime-execution-v4` provider.
//!
//! Each operation is admitted as every pane command is. Creating a program's
//! session (`launch`, `new-program-session`) awaits its startup and the
//! session's record; every other operation runs its synchronous body on the
//! host's blocking pool under the invocation's input authority.

use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
    self as api, TerminalCaptureCursor, TerminalCaptureResponse, TerminalExecutionError,
    TerminalExecutionRef, TerminalExecutionScreen, TerminalExecutionStatus, TerminalInputReceipt,
    TerminalLaunchReceipt, TerminalLaunchReservation, TerminalProgramOptions,
    TerminalReconciliation, TerminalRecoveryError, TerminalResolutionAction,
    TerminalResolutionReceipt, TerminalRetirementReceipt,
};
use bmux_plugin_sdk::author::{self, Call};
use switchy_uuid::Uuid;

use super::pane_commands::settled;
use super::{execution, pointer_grid, spawn};

type Execution<T> = author::Result<Result<T, TerminalExecutionError>>;
type Recovery<T> = author::Result<Result<T, TerminalRecoveryError>>;

fn denied(error: impl std::fmt::Debug) -> TerminalRecoveryError {
    TerminalRecoveryError::Denied {
        reason: format!("{error:?}"),
    }
}

impl api::v1::PaneRuntimeExecutionV4 for crate::PaneRuntimePlugin {
    async fn new_program_session(
        &self,
        cx: &Call,
        name: Option<String>,
        options: TerminalProgramOptions,
    ) -> Execution<TerminalExecutionRef> {
        let (host, ctx) = self.admitted(cx).await?;
        Ok(
            crate::runtime::execution::create(&host, name, options, move |id| {
                spawn::authorize_creation(&ctx, id, "session.create")
                    .map_err(crate::runtime::spawn_failure)
            })
            .await,
        )
    }

    async fn status(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
    ) -> Execution<TerminalExecutionStatus> {
        settled(self, cx, move |host, ctx| {
            execution::authorize(ctx, &execution, "read")
                .and_then(|()| crate::runtime::execution::status(host, &execution))
        })
        .await
    }

    async fn screen(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
    ) -> Execution<TerminalExecutionScreen> {
        settled(self, cx, move |host, ctx| {
            pointer_grid::legacy(
                execution::authorize(ctx, &execution, "read")
                    .and_then(|()| crate::runtime::execution::screen(host, &execution)),
            )
        })
        .await?
        .map_err(|response| {
            author::Error::failed(
                response
                    .error
                    .map_or_else(|| "screen unavailable".to_string(), |error| error.message),
            )
        })
    }

    async fn send(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        data: Vec<u8>,
    ) -> Execution<()> {
        settled(self, cx, move |host, ctx| {
            execution::authorize(ctx, &execution, "pane.direct_input").and_then(|()| {
                crate::runtime::execution::send(
                    host,
                    &execution,
                    data,
                    execution::input_authority(ctx, &execution)?,
                )
            })
        })
        .await
    }

    async fn resize(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        cols: u16,
        rows: u16,
    ) -> Execution<()> {
        settled(self, cx, move |host, ctx| {
            execution::authorize(ctx, &execution, "pane.resize")
                .and_then(|()| crate::runtime::execution::resize(host, &execution, cols, rows))
        })
        .await
    }

    async fn terminate(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        grace_ms: u32,
    ) -> Execution<TerminalExecutionStatus> {
        settled(self, cx, move |host, ctx| {
            crate::runtime::execution::terminate(host, &execution, grace_ms, || {
                execution::authorize(ctx, &execution, "pane.close")
            })
        })
        .await
    }

    async fn wait(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        timeout_ms: u32,
    ) -> Execution<TerminalExecutionStatus> {
        settled(self, cx, move |host, ctx| {
            crate::runtime::execution::wait(host, &execution, timeout_ms, || {
                execution::authorize(ctx, &execution, "read")
            })
        })
        .await
    }

    async fn reserve(
        &self,
        cx: &Call,
        launch_mutation_id: Uuid,
        options: TerminalProgramOptions,
    ) -> Recovery<TerminalLaunchReservation> {
        settled(self, cx, move |host, ctx| {
            crate::runtime::reservations::reserve(host, launch_mutation_id, options, |id| {
                spawn::authorize_creation(ctx, id, "session.create").map_err(denied)
            })
        })
        .await
    }

    async fn launch(
        &self,
        cx: &Call,
        reservation: TerminalLaunchReservation,
    ) -> Recovery<TerminalLaunchReceipt> {
        let (host, ctx) = self.admitted(cx).await?;
        Ok(
            crate::runtime::reservations::launch(&host, &reservation, move |id| {
                spawn::authorize_creation(&ctx, id, "session.create")
                    .map_err(crate::runtime::spawn_failure)
            })
            .await,
        )
    }

    async fn reconcile(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
    ) -> Recovery<TerminalReconciliation> {
        settled(self, cx, move |host, ctx| {
            spawn::authorize_session(ctx, execution.session_id, "read")
                .map_err(denied)
                .and_then(|()| crate::runtime::reservations::reconcile(host, &execution))
        })
        .await
    }

    async fn send_admitted(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        input_mutation_id: Uuid,
        data: Vec<u8>,
    ) -> Recovery<TerminalInputReceipt> {
        settled(self, cx, move |host, ctx| {
            spawn::authorize_session(ctx, execution.session_id, "pane.direct_input")
                .map_err(denied)
                .and_then(|()| {
                    crate::runtime::reservations::send_admitted(
                        host,
                        &execution,
                        input_mutation_id,
                        data,
                        execution::input_authority(ctx, &execution).map_err(denied)?,
                    )
                })
        })
        .await
    }

    async fn input_receipt(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        input_mutation_id: Uuid,
    ) -> Recovery<TerminalInputReceipt> {
        settled(self, cx, move |host, ctx| {
            spawn::authorize_session(ctx, execution.session_id, "read")
                .map_err(denied)
                .and_then(|()| {
                    crate::runtime::reservations::input_receipt(host, &execution, input_mutation_id)
                })
        })
        .await
    }

    #[allow(clippy::too_many_arguments)] // The generated operation's parameters.
    async fn resolve(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        resolution_mutation_id: Uuid,
        expected_revision: u64,
        action: TerminalResolutionAction,
        input_mutation_id: Option<Uuid>,
        grace_ms: u32,
    ) -> Recovery<TerminalResolutionReceipt> {
        settled(self, cx, move |host, ctx| {
            spawn::authorize_session(ctx, execution.session_id, "pane.close")
                .map_err(denied)
                .and_then(|()| {
                    crate::runtime::reservations::resolve(
                        host,
                        &execution,
                        resolution_mutation_id,
                        expected_revision,
                        action,
                        input_mutation_id,
                        grace_ms,
                        ctx,
                    )
                })
        })
        .await
    }

    async fn capture_resume(
        &self,
        cx: &Call,
        cursor: TerminalCaptureCursor,
        max_bytes: u32,
    ) -> Recovery<TerminalCaptureResponse> {
        settled(self, cx, move |host, ctx| {
            spawn::authorize_session(ctx, cursor.execution.session_id, "read")
                .map_err(denied)
                .and_then(|()| crate::runtime::reservations::capture(host, cursor, max_bytes))
        })
        .await
    }

    async fn retire(
        &self,
        cx: &Call,
        execution: TerminalExecutionRef,
        retirement_mutation_id: Uuid,
        expected_revision: u64,
    ) -> Recovery<TerminalRetirementReceipt> {
        settled(self, cx, move |host, ctx| {
            spawn::authorize_session(ctx, execution.session_id, "pane.close")
                .map_err(denied)
                .and_then(|()| {
                    crate::runtime::reservations::retire(
                        host,
                        &execution,
                        retirement_mutation_id,
                        expected_revision,
                    )
                })
        })
        .await
    }
}
