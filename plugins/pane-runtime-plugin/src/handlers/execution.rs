//! Authorization at the exact execution service boundary.
use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
    TerminalExecutionError as ExecutionError, TerminalExecutionRef as ExecutionRef,
};
use bmux_plugin_sdk::{NativeServiceContext, ServiceResponse};

/// Routes this plugin's BPDL declares `owner-local`: host readiness and
/// managed lifecycle, and the per-client write and attach policies that only
/// the host's permission owner sets.
fn owner_local_route(interface: &str, operation: &str) -> bool {
    interface == "pane-runtime-readiness-v1"
        || matches!(
            (interface, operation),
            ("pane-runtime-commands", "set-client-write-permission")
                | ("attach-runtime-commands", "set-client-attach-policy")
        )
}

/// Read-only queries in-process plugins make from background observers, which
/// act for no client: (plugin, interface, operation).
const HOST_INTERNAL_READS: &[(&str, &str, &str)] = &[
    // Tab status: each tab's panes, focus, running command and directory.
    ("bmux.tabs", "pane-runtime-state", "list-panes"),
    // Agent detection: what runs in each pane's foreground and what it shows.
    ("bmux.agents", "pane-runtime-state", "list-foreground-jobs"),
    ("bmux.agents", "pane-runtime-state", "pane-screen-text"),
    ("bmux.agents", "pane-runtime-state", "list-pane-signals"),
    // Tab status: what each pane signalled (title, directory, attention).
    ("bmux.tabs", "pane-runtime-state", "list-pane-signals"),
    // App names: each pane's process, whose tree is scanned for listening
    // ports, and the directory and title the app is named after.
    ("bmux.ports", "pane-runtime-state", "list-pane-processes"),
    ("bmux.ports", "pane-runtime-state", "list-pane-signals"),
    // Resource metrics: each pane's process, whose tree the performance
    // sampler measures (CPU, memory, process count) for the performance theme.
    (
        "bmux.performance",
        "pane-runtime-state",
        "list-pane-processes",
    ),
];

pub(super) fn authorize_route(ctx: &NativeServiceContext) -> Result<(), ServiceResponse> {
    authorize_route_origin(ctx).map(|_| ())
}

pub(super) fn authorize_route_origin(
    ctx: &NativeServiceContext,
) -> Result<bmux_plugin::StreamOrigin, ServiceResponse> {
    use bmux_plugin::StreamOrigin as StreamProvenance;
    let provenance = super::spawn::caller_provenance(ctx)
        .map_err(|error| ServiceResponse::error("authorization_denied", format!("{error:?}")))?;
    match provenance {
        // The server admitted this remote subject's request by its route's
        // access class; resource checks still use the subject. Owner-local
        // routes stay closed even when another plugin calls them on a remote
        // request's behalf.
        StreamProvenance::Admitted { .. }
            if owner_local_route(&ctx.request.service.interface_id, &ctx.request.operation) =>
        {
            Err(ServiceResponse::error(
                "authorization_denied",
                "owner-local route is not reachable remotely",
            ))
        }
        StreamProvenance::Local | StreamProvenance::Admitted { .. } => Ok(provenance),
        StreamProvenance::HostInternal
            if ctx.caller_client_id.is_none()
                && ctx.request.caller_plugin_id == "bmux.pane_runtime"
                && ctx.request.service.interface_id == "pane-runtime-readiness-v1"
                && matches!(
                    ctx.request.operation.as_str(),
                    "runtime-readiness" | "configure-managed-idle" | "fence-managed-idle"
                ) =>
        {
            Ok(provenance)
        }
        // In-process observers with no client make these reads (see
        // `HOST_INTERNAL_READS`).
        StreamProvenance::HostInternal
            if ctx.caller_client_id.is_none()
                && HOST_INTERNAL_READS.contains(&(
                    ctx.request.caller_plugin_id.as_str(),
                    ctx.request.service.interface_id.as_str(),
                    ctx.request.operation.as_str(),
                )) =>
        {
            Ok(provenance)
        }
        // The cluster plugin, in process, names the clients that observe frames
        // (`attach_state::authorize_observer` re-checks this exact pairing).
        StreamProvenance::HostInternal
            if ctx.caller_client_id.is_none()
                && ctx.request.caller_plugin_id == "bmux.cluster"
                && ctx.request.service.interface_id == "attach-runtime-state/v3"
                && matches!(
                    ctx.request.operation.as_str(),
                    "observe-pane-frames" | "observe-pane-frames-reset"
                ) =>
        {
            Ok(provenance)
        }
        StreamProvenance::Invalid | StreamProvenance::HostInternal => Err(ServiceResponse::error(
            "authorization_denied",
            "trusted caller provenance invalid or revoked",
        )),
    }
}

/// The cluster worker writing to an execution pane it runs. Its caller is the
/// cluster's peer connection, which attaches to no session here: the worker
/// authorized the write against its signed control lease before sending it.
fn cluster_execution_input(ctx: &NativeServiceContext) -> bool {
    ctx.request.caller_plugin_id == "bmux.cluster"
        && ctx.request.service.interface_id == "pane-runtime-commands"
        && ctx.request.operation == "execution-pane-input"
}

pub(crate) fn local_input_authority(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &switchy_thread::sync::Arc<NativeServiceContext>,
    session_id: switchy_uuid::Uuid,
) -> crate::runtime::input_authority::InputAuthority {
    // Shared, not copied: every check of every queued write reads the one
    // invocation context.
    let ctx = switchy_thread::sync::Arc::clone(ctx);
    let host = host.clone();
    crate::runtime::input_authority::InputAuthority::new(move || {
        let ctx = switchy_thread::sync::Arc::clone(&ctx);
        let host = host.clone();
        async move {
            if ctx.cancellation.is_cancelled() {
                return Err("local input cancelled".into());
            }
            // Hot path: an already-attached host-local client writing to its
            // attached session re-checks live in-memory revocation, observer
            // fence, and cleared-selection state without nested provenance or
            // permissions RPCs. `bmux.permissions` updates `client_can_write`
            // synchronously via `set-client-write-permission` on every role
            // mutation, and disconnect/detach/retarget clear the attached entry.
            if let Some(client) = ctx.caller_client_id
                && !cluster_execution_input(&ctx)
            {
                let client_id = bmux_session_models::ClientId(client);
                let target_session = bmux_session_models::SessionId(session_id);
                if super::attach_commands::is_local_attached_stream(
                    &host,
                    client_id,
                    target_session,
                ) {
                    if super::attach_commands::observer_identity(&host, client_id) {
                        return Err("observer connection cannot mutate pane runtime".into());
                    }
                    if host.cleared_selections().cleared(client) {
                        return Err(crate::runtime::NO_INPUT_TARGET.into());
                    }
                    let runtime = host
                        .registered_session_runtime()
                        .ok_or_else(|| "input runtime unavailable".to_string())?;
                    if !runtime.0.client_can_write(target_session, client_id) {
                        return Err("local input write permission revoked".into());
                    }
                    return Ok(());
                }
            }
            authorize_route(&ctx).map_err(|_| "local input authority ended".to_string())?;
            super::spawn::authorize_session(&ctx, session_id, "pane.direct_input")
                .await
                .map_err(|error| format!("{error:?}"))?;
            if let Some(client) = ctx.caller_client_id
                && !cluster_execution_input(&ctx)
            {
                let runtime = host
                    .registered_session_runtime()
                    .ok_or_else(|| "input runtime unavailable".to_string())?;
                if !runtime.0.client_can_write(
                    bmux_session_models::SessionId(session_id),
                    bmux_session_models::ClientId(client),
                ) {
                    return Err("local input write permission revoked".into());
                }
            }
            Ok(())
        }
    })
}

/// The authority queued input re-checks before each write: the invocation's
/// own host bridge, never ambient worker identity or caller-supplied IDs.
/// Its caller authorized the input before queueing it ([`authorize`]).
pub(crate) fn input_authority(
    ctx: &NativeServiceContext,
    execution: &ExecutionRef,
) -> crate::runtime::input_authority::InputAuthority {
    let ctx = switchy_thread::sync::Arc::new(ctx.clone());
    let execution = execution.clone();
    crate::runtime::input_authority::InputAuthority::new(move || {
        let ctx = switchy_thread::sync::Arc::clone(&ctx);
        let execution = execution.clone();
        async move {
            authorize(&ctx, &execution, "pane.direct_input")
                .await
                .map_err(|error| format!("{error:?}"))
        }
    })
}

/// Authorize `action` on `execution`'s session for `ctx`'s caller.
pub(crate) async fn authorize(
    ctx: &NativeServiceContext,
    execution: &ExecutionRef,
    action: &str,
) -> Result<(), ExecutionError> {
    if ctx.cancellation.is_cancelled() {
        return Err(ExecutionError::OperationFailed {
            reason: "execution request cancelled".into(),
        });
    }
    super::spawn::authorize_session(ctx, execution.session_id, action)
        .await
        .map_err(|error| ExecutionError::Denied {
            reason: format!("{error:?}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use bmux_plugin::StreamOrigin as StreamProvenance;
    use bmux_plugin_sdk::{
        ApiVersion, HostConnectionInfo, HostMetadata, HostScope, ProviderId, RegisteredService,
        ServiceKind, ServiceRequest, encode_service_message,
    };
    use std::collections::BTreeMap;
    use switchy_thread::sync::{Arc, Mutex};

    thread_local! {
        static TEST_ORIGIN: std::cell::RefCell<Arc<Mutex<StreamProvenance>>> =
            std::cell::RefCell::new(Arc::new(Mutex::new(StreamProvenance::Invalid)));
    }

    fn provenance_port(
        origin: Arc<Mutex<StreamProvenance>>,
        cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> bmux_plugin_sdk::PluginHostServices {
        bmux_plugin_sdk::PluginHostServices::new(
            // The SDK callback contract returns PluginError by value.
            #[allow(clippy::result_large_err)]
            move |request| {
                if cancellation.is_cancelled() {
                    return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "fixture invocation cancelled".into(),
                    });
                }
                // Origin is the host invocation intrinsic, never a domain service.
                assert_eq!(
                    request.capability,
                    bmux_plugin_sdk::CORE_INVOCATION_CAPABILITY
                );
                assert_eq!(request.kind, ServiceKind::Query);
                assert_eq!(
                    request.interface,
                    bmux_plugin_sdk::CORE_INVOCATION_INTERFACE_V1
                );
                assert_eq!(
                    request.operation,
                    bmux_plugin_sdk::CORE_INVOCATION_STREAM_ORIGIN_OPERATION_V1
                );
                assert_eq!(request.payload, &[] as &[u8]);
                let current = origin.lock().unwrap().clone();
                encode_service_message(&current)
            },
        )
    }

    fn context(interface: &str, operation: &str, payload: Vec<u8>) -> NativeServiceContext {
        context_with_cancellation(
            interface,
            operation,
            payload,
            bmux_plugin_sdk::ServiceCancellation::new(),
        )
    }

    fn context_with_cancellation(
        interface: &str,
        operation: &str,
        payload: Vec<u8>,
        cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> NativeServiceContext {
        let origin = TEST_ORIGIN.with(|current| Arc::clone(&current.borrow()));
        NativeServiceContext {
            host_service_port: Some(provenance_port(origin, cancellation)),
            plugin_id: "bmux.pane_runtime".into(),
            request: ServiceRequest {
                caller_plugin_id: "test.forged-owner".into(),
                service: RegisteredService {
                    capability: HostScope::new("bmux.pane_runtime.write").unwrap(),
                    kind: ServiceKind::Command,
                    interface_id: interface.into(),
                    provider: ProviderId::Plugin("bmux.pane_runtime".into()),
                },
                operation: operation.into(),
                payload,
            },
            required_capabilities: [].into(),
            provided_capabilities: [].into(),
            services: [].into(),
            available_capabilities: [].into(),
            enabled_plugins: [].into(),
            plugin_search_roots: [].into(),
            host: HostMetadata {
                product_name: "bmux".into(),
                product_version: "test".into(),
                plugin_api_version: ApiVersion::new(1, 0),
                plugin_abi_version: ApiVersion::new(1, 0),
            },
            connection: HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: Vec::new(),
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings: None,
            plugin_settings_map: BTreeMap::new().into(),
            caller_client_id: Some(crate::ids::new_uuid()),
            cancellation: bmux_plugin_sdk::CancellationToken::default(),
            host_kernel_bridge: None,
        }
    }

    #[test]
    fn provenance_query_failure_never_becomes_local_authority() {
        let mut ctx = context("pane-runtime-execution-v4", "send", Vec::new());
        ctx.host_service_port = None;
        assert!(super::super::spawn::caller_provenance(&ctx).is_err());
        ctx.host_service_port = Some(bmux_plugin_sdk::PluginHostServices::new(
            // The SDK callback contract returns PluginError by value.
            #[allow(clippy::result_large_err)]
            |_| {
                Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: "invocation origin requires an authenticated selected context".into(),
                })
            },
        ));
        assert!(super::super::spawn::caller_provenance(&ctx).is_err());
        ctx.host_service_port = Some(bmux_plugin_sdk::PluginHostServices::new(|_| {
            Ok(b"invalid checked response".to_vec())
        }));
        assert!(super::super::spawn::caller_provenance(&ctx).is_err());
    }

    #[test]
    fn host_internal_authority_is_limited_to_owned_lifecycle_operations() {
        let origin = Arc::new(Mutex::new(StreamProvenance::HostInternal));
        TEST_ORIGIN.with(|current| *current.borrow_mut() = Arc::clone(&origin));
        for operation in [
            "runtime-readiness",
            "configure-managed-idle",
            "fence-managed-idle",
        ] {
            let mut ctx = context("pane-runtime-readiness-v1", operation, Vec::new());
            // An absent external identity is necessary, but not authority itself.
            assert!(authorize_route(&ctx).is_err());
            ctx.caller_client_id = None;
            // Host provenance alone must not authorize another plugin's request.
            assert!(authorize_route(&ctx).is_err());
            ctx.request.caller_plugin_id = "bmux.pane_runtime".into();
            assert!(authorize_route(&ctx).is_ok());
            *origin.lock().unwrap() = StreamProvenance::Invalid;
            assert!(authorize_route(&ctx).is_err());
            *origin.lock().unwrap() = StreamProvenance::Admitted {
                subject_id: crate::ids::new_uuid(),
                connection_id: crate::ids::new_uuid(),
            };
            assert!(authorize_route(&ctx).is_err());
            *origin.lock().unwrap() = StreamProvenance::HostInternal;
            ctx.host_service_port = None;
            assert!(authorize_route(&ctx).is_err());
        }
        for operation in ["observe-pane-frames", "observe-pane-frames-reset"] {
            *origin.lock().unwrap() = StreamProvenance::HostInternal;
            let mut ctx = context("attach-runtime-state/v3", operation, Vec::new());
            ctx.caller_client_id = None;
            // Only the cluster plugin may name frame observers.
            assert!(authorize_route(&ctx).is_err());
            ctx.request.caller_plugin_id = "bmux.cluster".into();
            assert!(authorize_route(&ctx).is_ok());
            ctx.caller_client_id = Some(crate::ids::new_uuid());
            assert!(authorize_route(&ctx).is_err());
            ctx.caller_client_id = None;
            *origin.lock().unwrap() = StreamProvenance::Invalid;
            assert!(authorize_route(&ctx).is_err());
        }
        // Only the listed observers may make their reads without a client.
        for (plugin, operation, other_plugin) in [
            ("bmux.tabs", "list-panes", "bmux.agents"),
            ("bmux.agents", "list-foreground-jobs", "bmux.tabs"),
            ("bmux.agents", "pane-screen-text", "bmux.tabs"),
            ("bmux.agents", "list-pane-signals", "bmux.decoration"),
            ("bmux.tabs", "list-pane-signals", "bmux.decoration"),
            ("bmux.performance", "list-pane-processes", "bmux.decoration"),
        ] {
            *origin.lock().unwrap() = StreamProvenance::HostInternal;
            let mut ctx = context("pane-runtime-state", operation, Vec::new());
            ctx.caller_client_id = None;
            assert!(authorize_route(&ctx).is_err());
            ctx.request.caller_plugin_id = other_plugin.into();
            assert!(authorize_route(&ctx).is_err());
            ctx.request.caller_plugin_id = plugin.into();
            assert!(authorize_route(&ctx).is_ok());
            ctx.caller_client_id = Some(crate::ids::new_uuid());
            assert!(authorize_route(&ctx).is_err());
            ctx.caller_client_id = None;
            ctx.request.operation = "focus-pane".into();
            assert!(authorize_route(&ctx).is_err());
            ctx.request.operation = operation.into();
            *origin.lock().unwrap() = StreamProvenance::Invalid;
            assert!(authorize_route(&ctx).is_err());
        }
        *origin.lock().unwrap() = StreamProvenance::HostInternal;
        for (interface, operation) in [
            ("attach-runtime-state/v3", "observe-pane-frames-future"),
            ("pane-runtime-readiness-v1", "fence-unhealthy"),
            ("pane-runtime-readiness-v1", "future-operation"),
            ("pane-runtime-execution-v4", "send"),
            ("pane-runtime-execution-v4", "launch"),
            ("other-interface", "configure-managed-idle"),
        ] {
            let mut ctx = context(interface, operation, Vec::new());
            ctx.caller_client_id = None;
            ctx.request.caller_plugin_id = "bmux.pane_runtime".into();
            assert!(authorize_route(&ctx).is_err(), "{interface}/{operation}");
        }
    }

    #[switchy_async::test]
    async fn queued_service_input_rechecks_origin_and_cancellation() {
        let origin = Arc::new(Mutex::new(StreamProvenance::Local));
        TEST_ORIGIN.with(|current| *current.borrow_mut() = origin.clone());
        let cancellation = bmux_plugin_sdk::ServiceCancellation::new();
        let mut ctx = context_with_cancellation(
            "pane-runtime-execution-v4",
            "send",
            Vec::new(),
            cancellation.clone(),
        );
        ctx.caller_client_id = None;
        let execution = ExecutionRef {
            session_id: crate::ids::new_uuid(),
            pane_id: crate::ids::new_uuid(),
            execution_token: crate::ids::new_uuid(),
        };
        // No optional domain plugins: baseline local execution still works.
        let authority = input_authority(&ctx, &execution);
        let mut output = Vec::new();
        crate::runtime::input_delivery::deliver_into(&authority, &mut output, b"local")
            .await
            .unwrap();
        assert_eq!(output, b"local");
        let (tx, rx) = switchy_thread::sync::mpsc::channel();
        tx.send(authority).unwrap();
        *origin.lock().unwrap() = StreamProvenance::Invalid;
        assert!(
            crate::runtime::input_delivery::deliver_into(&rx.recv().unwrap(), &mut output, b"revoked")
                .await
                .is_err()
        );
        assert_eq!(output, b"local");
        *origin.lock().unwrap() = StreamProvenance::Local;
        let authority = input_authority(&ctx, &execution);
        // The host port observes live cancellation; token clones are snapshots.
        cancellation.cancel();
        assert!(
            crate::runtime::input_delivery::deliver_into(&authority, &mut output, b"cancelled")
                .await
                .is_err()
        );
        assert_eq!(output, b"local");
        *origin.lock().unwrap() = StreamProvenance::Admitted {
            subject_id: crate::ids::new_uuid(),
            connection_id: crate::ids::new_uuid(),
        };
        let remote = context("pane-runtime-execution-v4", "send", Vec::new());
        assert!(
            authorize(&remote, &execution, "pane.direct_input")
                .await
                .is_err()
        );
        assert!(
            crate::runtime::input_delivery::deliver_into(&input_authority(&remote, &execution), &mut output, b"remote")
                .await
                .is_err()
        );
    }

    #[switchy_async::test]
    async fn legacy_local_queue_keeps_authority_after_ingress_scope() {
        use crate::runtime::input_authority::{local_command, with_local};
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let origin = Arc::new(Mutex::new(StreamProvenance::Local));
        TEST_ORIGIN.with(|current| *current.borrow_mut() = origin.clone());
        let cancellation = bmux_plugin_sdk::ServiceCancellation::new();
        let mut ctx = context_with_cancellation(
            "attach-runtime-commands",
            "attach-input",
            Vec::new(),
            cancellation.clone(),
        );
        ctx.caller_client_id = None;
        let session = bmux_session_models::SessionId(crate::ids::new_uuid());
        let command = with_local(host, ctx.clone(), || {
            local_command(host, b"queued".to_vec(), session)
        });
        let crate::runtime::PaneRuntimeCommand::AuthorizedInput(bytes, authority) = command else {
            panic!("service input lost authority");
        };
        let mut output = Vec::new();
        crate::runtime::input_delivery::deliver_into(&authority, &mut output, &bytes).await.unwrap();
        assert_eq!(output, b"queued");
        cancellation.cancel();
        assert!(
            crate::runtime::input_delivery::deliver_into(&authority, &mut output, &bytes)
                .await
                .is_err()
        );
        assert_eq!(output, b"queued");
        // Scope restoration keeps ordinary in-process terminal input unchanged.
        assert!(matches!(
            local_command(host, b"local".to_vec(), session),
            crate::runtime::PaneRuntimeCommand::Input(_)
        ));
    }

    #[test]
    fn local_route_waits_after_handler_unlock_and_propagates_write_failure() {
        use crate::runtime::input_authority::{settled_local_command, with_local_settled};
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let origin = Arc::new(Mutex::new(StreamProvenance::Local));
        TEST_ORIGIN.with(|current| *current.borrow_mut() = origin);
        let mut ctx = context("attach-runtime-commands", "attach-input", Vec::new());
        ctx.caller_client_id = None;
        let session = bmux_session_models::SessionId(crate::ids::new_uuid());
        let manager = Arc::new(Mutex::new(()));
        let (sender, receiver) = switchy_thread::sync::mpsc::sync_channel(1);
        let writer_manager = manager.clone();
        let writer = switchy_thread::thread::spawn(move || {
            let crate::runtime::PaneRuntimeCommand::AdmittedInput(
                bytes,
                acknowledgement,
                _permit,
                _authority,
            ) = receiver.recv().unwrap()
            else {
                panic!("service input must be acknowledged");
            };
            // This would deadlock if receipt waiting happened in the handler
            // while the manager was still locked.
            let _manager = writer_manager.lock().unwrap();
            assert_eq!(bytes, b"literal\r");
            acknowledgement
                .send(Err("partial write; do not replay".into()))
                .unwrap();
        });
        let result = with_local_settled(host, ctx, || {
            let _manager = manager.lock().unwrap();
            assert!(
                sender
                    .send(settled_local_command(host, b"literal\r".to_vec(), session).unwrap())
                    .is_ok()
            );
            "enqueue is not success"
        });
        assert_eq!(result.unwrap_err(), "partial write; do not replay");
        writer.join().unwrap();
    }

    #[switchy_async::test]
    #[allow(clippy::result_large_err)] // Test router must return the SDK's fixed error type.
    async fn service_boundary_denies_owner_local_remote_and_rechecks_mutations() {
        let origin = Arc::new(Mutex::new(StreamProvenance::Admitted {
            subject_id: crate::ids::new_uuid(),
            connection_id: crate::ids::new_uuid(),
        }));
        TEST_ORIGIN.with(|current| *current.borrow_mut() = Arc::clone(&origin));
        for (interface, operation) in [
            ("pane-runtime-commands", "set-client-write-permission"),
            ("attach-runtime-commands", "set-client-attach-policy"),
            ("pane-runtime-readiness-v1", "fence-unhealthy"),
            ("pane-runtime-readiness-v1", "runtime-readiness"),
        ] {
            let response = super::authorize_route(&context(interface, operation, Vec::new()));
            assert_eq!(
                response.unwrap_err().error.unwrap().code,
                "authorization_denied"
            );
        }
        let execution = ExecutionRef {
            session_id: crate::ids::new_uuid(),
            pane_id: crate::ids::new_uuid(),
            execution_token: crate::ids::new_uuid(),
        };
        let ctx = context("pane-runtime-execution-v4", "send", Vec::new());
        for action in [
            "pane.direct_input",
            "pane.resize",
            "pane.close",
            "session.create",
        ] {
            // Missing permissions cannot become remote local fallback.
            assert!(
                super::super::spawn::authorize_session(&ctx, execution.session_id, action)
                    .await
                    .is_err()
            );
        }
        // The execution provider's `send` checks this before it writes.
        assert!(matches!(
            super::authorize(&ctx, &execution, "pane.direct_input").await,
            Err(ExecutionError::Denied { .. })
        ));
        *origin.lock().unwrap() = StreamProvenance::Invalid;
        let response = super::authorize_route(&context(
            "pane-runtime-presentation-v1",
            "capabilities",
            Vec::new(),
        ));
        assert_eq!(
            response.unwrap_err().error.unwrap().code,
            "authorization_denied"
        );
        *origin.lock().unwrap() = StreamProvenance::HostInternal;
        assert!(
            super::authorize_route(&context(
                "pane-runtime-presentation-v1",
                "capabilities",
                Vec::new()
            ))
            .is_err()
        );
        let mut unbound = context("pane-runtime-presentation-v1", "capabilities", Vec::new());
        unbound.host_kernel_bridge = None;
        assert!(super::authorize_route(&unbound).is_err());
        *origin.lock().unwrap() = StreamProvenance::Local;
        // No clients, connections, permissions, or other domain services exist.
        assert!(ctx.enabled_plugins.is_empty() && ctx.services.is_empty());
        assert!(
            super::super::spawn::authorize_session(
                &ctx,
                crate::ids::new_uuid(),
                "pane.direct_input"
            )
            .await
            .is_ok()
        );
        assert!(
            super::authorize_route(&context(
                "pane-runtime-presentation-v1",
                "capabilities",
                encode_service_message(&()).unwrap(),
            ))
            .is_ok()
        );
    }
}
