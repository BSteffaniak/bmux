//! Pane-runtime adapter used by the cluster worker registry.
//!
//! Every operation goes through generated pane-runtime clients over an owned
//! host caller, so production and tests share exactly the same transport
//! behavior.

use crate::worker_runtime::{WorkerLeaseVerifier, WorkerPaneRuntime, WorkerRegistry};
use bmux_cluster_plugin_api::cluster_types::{
    WorkerAdoptionSpec, WorkerAuthority, WorkerLaunchSpec, WorkerServiceError, WorkerSignal,
};
use bmux_pane_runtime_plugin_api::{attach_runtime_state, pane_runtime_commands};
use bmux_plugin::TypedServiceCaller;
use switchy_thread::sync::Arc;

switchy_async::task_local! {
    /// The caller of the service invocation being served, while it is served.
    static INVOCATION_CALLER: Arc<TypedServiceCaller>;
}

/// Run `work` as the body of the service invocation `caller` was captured from.
///
/// Pane-runtime calls the worker makes while serving it carry that invocation's
/// authority and provenance, which pane runtime authorizes; the caller captured
/// at registration belongs to no invocation and is refused.
pub async fn serving_invocation<F: std::future::Future>(
    caller: Arc<TypedServiceCaller>,
    work: F,
) -> F::Output {
    INVOCATION_CALLER.scope(caller, work).await
}

/// The local pane an execution runs in. Each execution of a logical pane gets
/// its own: pane-runtime state keyed by pane (such as an application's
/// resurrection checkpoint) belongs to one execution and must not be found by
/// the next generation. Derived, so relaunching an execution finds its pane.
fn execution_pane_id(execution_id: switchy_uuid::Uuid) -> switchy_uuid::Uuid {
    let mut digest = switchy_digest::Sha256::new();
    digest.update(b"bmux.cluster.execution-pane.v1\0");
    digest.update(execution_id.as_bytes());
    let bytes: [u8; 16] = digest.finalize()[..16]
        .try_into()
        .expect("SHA-256 prefix length");
    switchy_uuid::Uuid::from_bytes(bytes)
}

pub struct TypedPaneRuntime {
    caller: Arc<TypedServiceCaller>,
}

impl TypedPaneRuntime {
    #[must_use]
    pub const fn new(caller: Arc<TypedServiceCaller>) -> Self {
        Self { caller }
    }

    /// The invocation being served, else the caller this runtime was built with.
    fn caller(&self) -> Arc<TypedServiceCaller> {
        INVOCATION_CALLER
            .try_with(Arc::clone)
            .unwrap_or_else(|_| Arc::clone(&self.caller))
    }

    /// Pane runtime did not answer, so whether the operation was applied is not
    /// known. Callers repeat what is `Unavailable`, which would type an input
    /// twice; only [`Self::launch`] is safe to repeat.
    fn dispatch_error(
        operation: &'static str,
        error: impl std::fmt::Display,
    ) -> WorkerServiceError {
        WorkerServiceError::LocalRuntime {
            reason: format!("pane-runtime {operation} dispatch failed: {error}"),
        }
    }

    fn service_error(operation: &'static str, error: impl std::fmt::Debug) -> WorkerServiceError {
        WorkerServiceError::LocalRuntime {
            reason: format!("pane-runtime {operation} failed: {error:?}"),
        }
    }

    const fn pane_signal(signal: WorkerSignal) -> pane_runtime_commands::PaneProcessSignal {
        match signal {
            WorkerSignal::Interrupt => pane_runtime_commands::PaneProcessSignal::Interrupt,
            WorkerSignal::Terminate => pane_runtime_commands::PaneProcessSignal::Terminate,
            WorkerSignal::Kill => pane_runtime_commands::PaneProcessSignal::Kill,
            WorkerSignal::Hangup => pane_runtime_commands::PaneProcessSignal::Hangup,
        }
    }
}

impl WorkerPaneRuntime for TypedPaneRuntime {
    async fn launch(
        &self,
        authority: &WorkerAuthority,
        spec: &WorkerLaunchSpec,
    ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
        if spec.cols == 0 || spec.rows == 0 {
            return Err(WorkerServiceError::InvalidRequest {
                reason: "worker launch dimensions must be positive".to_string(),
            });
        }
        // No program: the pane runs this worker machine's configured shell.
        let program = spec
            .program
            .as_deref()
            .map(str::trim)
            .filter(|program| !program.is_empty())
            .map(ToOwned::to_owned);
        if program.is_none() && !spec.args.is_empty() {
            return Err(WorkerServiceError::InvalidRequest {
                reason: "launch arguments require a program".to_string(),
            });
        }
        let session_id = authority.execution_id.value;
        let pane_id = execution_pane_id(session_id);
        let caller = self.caller();
        let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller.as_ref());
        let launch = pane_runtime_commands::client::ensure_execution_pane(
            &mut client,
            session_id,
            pane_id,
            Some(format!("cluster:{}", authority.pane_id.value)),
            program,
            spec.args.clone(),
            spec.cwd.clone(),
            spec.env
                .iter()
                .map(|entry| pane_runtime_commands::EnvironmentEntry {
                    key: entry.key.clone(),
                    value: entry.value.clone(),
                })
                .collect(),
            spec.rows,
            spec.cols,
        )
        .await
        // Asked again, pane runtime finds the pane of this execution.
        .map_err(|error| WorkerServiceError::Unavailable {
            reason: format!("pane-runtime ensure execution pane dispatch failed: {error}"),
        })?;
        launch.map_err(|error| Self::service_error("ensure execution pane", error))?;
        Ok((session_id, pane_id))
    }

    async fn adopt(
        &self,
        _authority: &WorkerAuthority,
        spec: &WorkerAdoptionSpec,
    ) -> Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError> {
        let caller = self.caller();
        let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller.as_ref());
        let result = bmux_pane_runtime_plugin_api::pane_runtime_state::client::get_pane(
            &mut client,
            spec.local_session_id,
            spec.local_pane_id,
        )
        .await
        .map_err(|error| Self::dispatch_error("adopt query", error))?;
        result.map_err(|error| Self::service_error("adopt query", error))?;
        Ok((spec.local_session_id, spec.local_pane_id))
    }

    async fn input(
        &self,
        session_id: switchy_uuid::Uuid,
        pane_id: switchy_uuid::Uuid,
        data: &[u8],
    ) -> Result<(), WorkerServiceError> {
        let caller = self.caller();
        let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller.as_ref());
        pane_runtime_commands::client::execution_pane_input(
            &mut client,
            session_id,
            pane_id,
            data.to_vec(),
        )
        .await
        .map_err(|error| Self::dispatch_error("input", error))?
        .map(|_| ())
        .map_err(|error| Self::service_error("input", error))
    }

    async fn observe(
        &self,
        client_id: switchy_uuid::Uuid,
        targets: &[(switchy_uuid::Uuid, switchy_uuid::Uuid)],
        max_history_lines: u32,
    ) -> Result<(), WorkerServiceError> {
        // The cluster plugin itself, in process, names the observing client;
        // pane runtime admits frame observers only from it, never from the
        // invocation being served.
        let caller = Arc::clone(&self.caller);
        let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller.as_ref());
        attach_runtime_state::client::observe_pane_frames(
            &mut client,
            client_id,
            targets
                .iter()
                .map(|(session_id, pane_id)| attach_runtime_state::ObservedPane {
                    session_id: *session_id,
                    pane_id: *pane_id,
                })
                .collect(),
            max_history_lines,
        )
        .await
        .map_err(|error| Self::dispatch_error("observe", error))?
        .map(|_| ())
        .map_err(|error| Self::service_error("observe", error))
    }

    async fn resize(
        &self,
        session_id: switchy_uuid::Uuid,
        pane_id: switchy_uuid::Uuid,
        cols: u16,
        rows: u16,
    ) -> Result<(), WorkerServiceError> {
        let caller = self.caller();
        let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller.as_ref());
        pane_runtime_commands::client::pane_set_pty_size(
            &mut client,
            session_id,
            pane_id,
            rows,
            cols,
        )
        .await
        .map_err(|error| Self::dispatch_error("resize", error))?
        .map(|_| ())
        .map_err(|error| Self::service_error("resize", error))
    }

    async fn signal(
        &self,
        session_id: switchy_uuid::Uuid,
        pane_id: switchy_uuid::Uuid,
        signal: WorkerSignal,
    ) -> Result<(), WorkerServiceError> {
        let caller = self.caller();
        let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller.as_ref());
        pane_runtime_commands::client::pane_signal(
            &mut client,
            session_id,
            pane_id,
            Self::pane_signal(signal),
        )
        .await
        .map_err(|error| Self::dispatch_error("signal", error))?
        .map(|_| ())
        .map_err(|error| Self::service_error("signal", error))
    }

    fn restart(
        &self,
        _session_id: switchy_uuid::Uuid,
        _pane_id: switchy_uuid::Uuid,
        _spec: &WorkerLaunchSpec,
    ) -> impl std::future::Future<
        Output = Result<(switchy_uuid::Uuid, switchy_uuid::Uuid), WorkerServiceError>,
    > + Send {
        std::future::ready(Err(WorkerServiceError::Unavailable {
            reason: "in-place restart is prohibited; commit a replacement execution".to_string(),
        }))
    }

    async fn close(
        &self,
        session_id: switchy_uuid::Uuid,
        pane_id: switchy_uuid::Uuid,
    ) -> Result<(), WorkerServiceError> {
        let caller = self.caller();
        let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller.as_ref());
        pane_runtime_commands::client::destroy_execution_pane(&mut client, session_id, pane_id)
            .await
            .map_err(|error| Self::dispatch_error("close", error))?
            .map(|_| ())
            .map_err(|error| Self::service_error("close", error))
    }

    async fn contains(&self, session_id: switchy_uuid::Uuid, pane_id: switchy_uuid::Uuid) -> bool {
        let caller = self.caller();
        let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller.as_ref());
        bmux_pane_runtime_plugin_api::pane_runtime_state::client::get_pane(
            &mut client,
            session_id,
            pane_id,
        )
        .await
        .is_ok_and(|result| result.is_ok())
    }
}

#[must_use]
pub fn local_worker_registry<V>(
    caller: Arc<TypedServiceCaller>,
    local_node_id: impl Into<String>,
    verifier: V,
) -> Arc<WorkerRegistry<TypedPaneRuntime, V>>
where
    V: WorkerLeaseVerifier,
{
    Arc::new(WorkerRegistry::new(
        local_node_id,
        TypedPaneRuntime::new(caller),
        verifier,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_cluster_plugin_api::cluster_types::{
        CommandId, ExecutionId, LogicalPaneId, WorkerExecution, WorkerExecutionState,
        WorkerOperationClass, WorkspaceId,
    };
    use switchy_thread::sync::Mutex;

    struct AcceptLease;

    // A fake answers at once; the trait is async by signature.
    #[allow(clippy::unused_async_trait_impl)]
    impl WorkerLeaseVerifier for AcceptLease {
        fn check_signature(&self, _: &WorkerAuthority, _: &[u8]) -> Result<(), WorkerServiceError> {
            Ok(())
        }

        async fn confirm(&self, _: &WorkerAuthority) -> Result<u64, WorkerServiceError> {
            Ok(0)
        }

        fn recheck(&self, _: &WorkerAuthority, revision: u64) -> Result<u64, WorkerServiceError> {
            Ok(revision)
        }
    }

    /// A caller whose pane runtime applies every call, listed in `applied`,
    /// and whose replies are all lost.
    fn replies_lost(applied: Arc<Mutex<Vec<String>>>) -> Arc<TypedServiceCaller> {
        let services = bmux_plugin_sdk::PluginHostServices::new(|_| {
            unreachable!("the worker calls pane runtime asynchronously")
        })
        .with_async(move |request| {
            applied.lock().unwrap().push(request.operation);
            Box::pin(std::future::ready(Err(
                bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: "the reply timed out".to_string(),
                },
            )))
        });
        let version = bmux_plugin_sdk::ApiVersion::new(1, 0);
        Arc::new(TypedServiceCaller::from_registration_context(
            &bmux_plugin_sdk::TypedServiceRegistrationContext {
                plugin_id: "bmux.cluster",
                host_service_port: Some(&services),
                host_kernel_bridge: None,
                required_capabilities: &[],
                provided_capabilities: &[],
                services: &[],
                available_capabilities: &[],
                enabled_plugins: &[],
                plugin_search_roots: &[],
                host: &bmux_plugin_sdk::HostMetadata {
                    product_name: "test".to_string(),
                    product_version: "1".to_string(),
                    plugin_api_version: version,
                    plugin_abi_version: version,
                },
                connection: &bmux_plugin_sdk::HostConnectionInfo {
                    config_dir: String::new(),
                    config_dir_candidates: Vec::new(),
                    runtime_dir: String::new(),
                    data_dir: String::new(),
                    state_dir: String::new(),
                },
                plugin_settings_map: &std::collections::BTreeMap::new(),
            },
        ))
    }

    fn lease(sequence: u64, operation_class: WorkerOperationClass) -> WorkerAuthority {
        let id = switchy_uuid::Uuid::from_u128;
        WorkerAuthority {
            cluster_id: "cluster:test".to_string(),
            workspace_id: WorkspaceId { value: id(1) },
            pane_id: LogicalPaneId { value: id(2) },
            execution_id: ExecutionId { value: id(3) },
            generation: 1,
            control_term: 1,
            lease_sequence: sequence,
            operation_class,
            principal_id: "principal:test".to_string(),
            issuer_node_id: "node:issuer".to_string(),
            audience_node_id: "node:local".to_string(),
            lease_id: id(100 + u128::from(sequence)),
            lease_issued_at_unix_ms: 1,
            lease_duration_ms: 5_000,
            lease_signature: vec![1],
        }
    }

    /// Pane runtime wrote the input and its reply was lost. The answer is one
    /// the attach client does not retry, and when that answer is lost as well,
    /// the ingress's retry under a fresh lease gets it again.
    #[switchy_async::test]
    async fn an_input_whose_reply_is_lost_is_not_applied_twice() {
        let applied = Arc::new(Mutex::new(Vec::new()));
        let registry =
            local_worker_registry(replies_lost(applied.clone()), "node:local", AcceptLease);
        registry
            .reconcile(vec![WorkerExecution {
                authority: lease(1, WorkerOperationClass::Lifecycle),
                local_session_id: switchy_uuid::Uuid::from_u128(4),
                local_pane_id: switchy_uuid::Uuid::from_u128(5),
                state: WorkerExecutionState::Ready,
                exit_code: None,
            }])
            .await
            .unwrap();
        applied.lock().unwrap().clear();

        let command = |id| CommandId {
            value: switchy_uuid::Uuid::from_u128(id),
        };
        for sequence in 2..5 {
            let answer = registry
                .input(
                    &command(10),
                    &lease(sequence, WorkerOperationClass::Interactive),
                    b"rm x\r",
                    sequence,
                )
                .await;
            assert!(
                matches!(answer, Err(WorkerServiceError::LocalRuntime { .. })),
                "{answer:?}"
            );
        }
        assert_eq!(applied.lock().unwrap().len(), 1, "{applied:?}");
        // What is typed next is another command.
        registry
            .input(
                &command(11),
                &lease(5, WorkerOperationClass::Interactive),
                b"y",
                5,
            )
            .await
            .unwrap_err();
        assert_eq!(applied.lock().unwrap().len(), 2, "{applied:?}");
    }

    /// Only a launch may be repeated when its reply is lost.
    #[switchy_async::test]
    async fn only_a_launch_whose_reply_is_lost_is_unavailable() {
        let runtime = TypedPaneRuntime::new(replies_lost(Arc::default()));
        let (session, pane) = (switchy_uuid::Uuid::nil(), switchy_uuid::Uuid::nil());
        let spec = WorkerLaunchSpec {
            program: None,
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
        };
        let launched = runtime
            .launch(&lease(1, WorkerOperationClass::Lifecycle), &spec)
            .await;
        assert!(
            matches!(launched, Err(WorkerServiceError::Unavailable { .. })),
            "{launched:?}"
        );
        for answer in [
            runtime.input(session, pane, b"x").await,
            runtime.resize(session, pane, 80, 24).await,
            runtime.signal(session, pane, WorkerSignal::Interrupt).await,
            runtime.close(session, pane).await,
        ] {
            assert!(
                matches!(answer, Err(WorkerServiceError::LocalRuntime { .. })),
                "{answer:?}"
            );
        }
    }
}
