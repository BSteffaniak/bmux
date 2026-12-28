#[cfg(test)]
mod tests {
    use super::super::*;
    use bmux_plugin_sdk::HostServiceDispatch;

    /// The selected host reactor for fixtures: the test's own runtime when
    /// there is one, otherwise a shared self-driving runtime.
    fn test_runtime() -> switchy_async::runtime::Handle {
        static RUNTIME: switchy_thread::sync::OnceLock<switchy_async::runtime::Runtime> =
            switchy_thread::sync::OnceLock::new();
        switchy_async::runtime::Handle::try_current().unwrap_or_else(|_| {
            RUNTIME
                .get_or_init(|| {
                    switchy_async::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .enable_all()
                        .build()
                        .expect("fixture runtime")
                })
                .handle()
        })
    }

    fn declaration() -> bmux_plugin::PluginDeclaration {
        bmux_plugin::PluginManifest::from_toml_str(
            "id='example.owner'\nname='Owner'\nversion='1.0.0'\n",
        )
        .unwrap()
        .to_declaration()
        .unwrap()
    }

    #[switchy_async::test]
    async fn lifecycle_observation_polls_author_off_worker_through_async_settlement() {
        use bmux_plugin_sdk::definition::{
            ComponentRole, PluginDefinition, PluginInstance, PluginLifecycleContext, PluginMetadata,
        };
        struct Author {
            observer: switchy_thread::thread::ThreadId,
            polls: Arc<switchy_thread::sync::atomic::AtomicUsize>,
        }
        impl PluginInstance for Author {
            fn activate_with_async(
                &self,
                _: PluginLifecycleContext,
                _: bmux_plugin_sdk::HostAsyncHandle,
            ) -> bmux_plugin_sdk::PluginFuture<'_, bmux_plugin_sdk::PluginResult<()>> {
                Box::pin(async move {
                    assert_ne!(switchy_thread::thread::current().id(), self.observer);
                    self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    switchy_async::time::sleep(std::time::Duration::from_millis(2)).await;
                    assert_ne!(switchy_thread::thread::current().id(), self.observer);
                    self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
            }
        }
        let polls = Arc::new(switchy_thread::sync::atomic::AtomicUsize::new(0));
        let seen = polls.clone();
        let observer = switchy_thread::thread::current().id();
        let artifact = bmux_plugin::DefinitionArtifact::from_definition(PluginDefinition::new(
            PluginMetadata {
                plugin_id: "example.owner".into(),
                version: "1".into(),
                roles: vec![ComponentRole::Backend],
                required_capabilities: vec![],
                contracts: vec![],
                manifest_toml: None,
            },
            move |_| {
                Ok(Arc::new(Author {
                    observer,
                    polls: seen.clone(),
                }) as Arc<dyn PluginInstance>)
            },
        ));
        let execution = artifact
            .create(PluginRuntimeScopeId::new(), ComponentRole::Backend, &[])
            .unwrap();
        // Production selects the host reactor before activation; observation
        // fails closed without it rather than borrowing the polling thread's.
        execution
            .bind_callback_runtime(switchy_async::runtime::Handle::current())
            .unwrap();
        let native: NativeLifecycleContext = serde_json::from_value(serde_json::json!({
            "plugin_id": "example.owner", "host": crate::runtime::plugin_runtime::plugin_host_metadata(),
            "connection": { "config_dir": "/selected/config", "runtime_dir": "/selected/runtime",
                "data_dir": "/selected/data", "state_dir": "/selected/state" }
        })).unwrap();
        let id = execution
            .begin_activation(
                native.clone(),
                bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent,
            )
            .unwrap();
        assert!(matches!(
            ProductionPlugin::observe(&execution, id).await.unwrap(),
            NativeOutcome::Unit
        ));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let cleanup = execution.begin_deactivation(native).await.unwrap();
        assert!(matches!(
            ProductionPlugin::observe_with_cleanup(&execution, cleanup, true)
                .await
                .unwrap(),
            NativeOutcome::Unit
        ));
        execution.destroy().await.unwrap();
    }

    #[switchy_async::test]
    async fn trusted_async_executor_moves_callback_off_observer_thread() {
        let result =
            crate::runtime::plugin_kernel::AuthenticatedServiceInvocation::dispatch_host_callback(
                switchy_async::runtime::Handle::current(),
                || {
                    // The callback is executed by the trusted host, not by a caller
                    // declaring a marker in operation metadata.
                    Ok(switchy_thread::thread::current().id())
                },
            )
            .await
            .unwrap();
        assert_ne!(result, switchy_thread::thread::current().id());
    }

    #[switchy_async::test]
    async fn asynchronous_host_dispatch_rejects_another_instance_before_scheduling() {
        let owner = bmux_plugin_runtime::InstanceScope::new(PluginRuntimeScopeId::new());
        let other = bmux_plugin_runtime::InstanceScope::new(PluginRuntimeScopeId::new());
        let activation = other
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        let error = {
            let port = KernelServices {
                declaration: Arc::new(declaration()),
                instance: owner.id(),
                authority: None,
                services: Vec::new().into(),
                builtins: Arc::new(switchy_thread::sync::OnceLock::new()),
                command_route: None,
                runtime: test_runtime(),
            };
            port.invoke_owned(
                invocation.clone(),
                bmux_plugin_sdk::HostServiceOwnedRequest::new(
                    "example.query",
                    bmux_plugin_sdk::ServiceKind::Query,
                    "example.interface/v1",
                    "read",
                    Vec::new(),
                ),
            )
            .await
            .unwrap_err()
        };
        assert!(error.to_string().contains("instance mismatch"));
        invocation.close().unwrap();
        invocation.finish().unwrap();
    }

    #[test]
    fn lifecycle_failure_diagnostic_preserves_original_outcome_and_cleanup_identity() {
        let outcome = NativeOutcome::Error {
            code: 17,
            message: "original activation failure".into(),
        };
        let error = observation_ack_error(41, &outcome, &failure("cleanup still required"));
        let text = error.to_string();
        assert!(text.contains("original activation failure"));
        assert!(text.contains("cleanup still required"));
        assert!(text.contains("41"));
    }

    #[test]
    fn bound_kernel_dispatch_rejects_another_instance_before_routing() {
        let owner = bmux_plugin_runtime::InstanceScope::new(PluginRuntimeScopeId::new());
        let other = bmux_plugin_runtime::InstanceScope::new(PluginRuntimeScopeId::new());
        let activation = other
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        let port = KernelServices {
            declaration: Arc::new(declaration()),
            instance: owner.id(),
            authority: None,
            services: Vec::new().into(),
            builtins: Arc::new(switchy_thread::sync::OnceLock::new()),
            command_route: None,
            runtime: test_runtime(),
        };
        let error = port
            .invoke(
                &invocation,
                bmux_plugin_sdk::HostServiceRequest::new(
                    "example.query",
                    bmux_plugin_sdk::ServiceKind::Query,
                    "example.interface/v1",
                    "read",
                    &[],
                ),
            )
            .unwrap_err();
        drop(port);
        assert!(error.to_string().contains("instance mismatch"));
    }

    #[test]
    fn direct_service_context_provenance_uses_selected_kernel_port_without_bridge() {
        use bmux_plugin::ServiceCaller;
        use bmux_plugin_sdk::{
            NativeServiceContext, ProviderId, RegisteredService, ServiceKind, ServiceRequest,
        };
        let calls = Arc::new(switchy_thread::sync::atomic::AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let port = bmux_plugin_sdk::PluginHostServices::new(|_| {
            Err(failure(
                "provenance must use kernel port, not service transport",
            ))
        })
        .with_kernel(move |bytes| {
            assert!(matches!(
                bmux_ipc::decode::<bmux_ipc::Request>(bytes).unwrap(),
                bmux_ipc::Request::CurrentStreamProvenance
            ));
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            bmux_ipc::encode(&bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                provenance: bmux_ipc::StreamProvenance::HostInternal,
            })
            .map_err(|error| failure(error.to_string()))
        });
        let paths = bmux_config::ConfigPaths::default();
        let context = NativeServiceContext {
            plugin_id: "example.direct-context".into(),
            request: ServiceRequest {
                caller_plugin_id: "not-authority".into(),
                service: RegisteredService {
                    capability: HostScope::new("example.identity").unwrap(),
                    kind: ServiceKind::Query,
                    interface_id: "example.identity/v1".into(),
                    provider: ProviderId::Plugin("example.direct-context".into()),
                },
                operation: "origin".into(),
                payload: Vec::new(),
            },
            required_capabilities: [].into(),
            provided_capabilities: [].into(),
            services: [].into(),
            available_capabilities: [].into(),
            enabled_plugins: [].into(),
            plugin_search_roots: [].into(),
            host: crate::runtime::plugin_runtime::plugin_host_metadata(),
            connection: bmux_plugin_sdk::HostConnectionInfo {
                config_dir: paths.config_dir.to_string_lossy().into_owned(),
                config_dir_candidates: Vec::new(),
                runtime_dir: paths.runtime_dir.to_string_lossy().into_owned(),
                data_dir: paths.data_dir.to_string_lossy().into_owned(),
                state_dir: paths.state_dir.to_string_lossy().into_owned(),
            },
            settings: None,
            plugin_settings_map: BTreeMap::new().into(),
            caller_client_id: None,
            cancellation: bmux_plugin_sdk::CancellationToken::none(),
            host_kernel_bridge: None,
            host_service_port: Some(port),
        };
        let result = context
            .execute_kernel_request(bmux_ipc::Request::CurrentStreamProvenance)
            .expect("direct foundational context must preserve the selected kernel authority");
        assert!(matches!(
            result,
            bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                provenance: bmux_ipc::StreamProvenance::HostInternal,
            }
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn selected_host_storage_uses_instance_binding_not_plugin_transport() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let cap = HostScope::new("bmux.storage").unwrap();
        let mut declaration = declaration();
        declaration.required_capabilities.insert(cap.clone());
        let services = vec![
            bmux_plugin_sdk::RegisteredService {
                capability: cap.clone(),
                kind: bmux_plugin_sdk::ServiceKind::Query,
                interface_id: "storage-query/v1".into(),
                provider: bmux_plugin_sdk::ProviderId::Host,
            },
            bmux_plugin_sdk::RegisteredService {
                capability: cap.clone(),
                kind: bmux_plugin_sdk::ServiceKind::Command,
                interface_id: "storage-command/v1".into(),
                provider: bmux_plugin_sdk::ProviderId::Host,
            },
        ];
        let primitives = bmux_plugin::InvocationHostBuiltins::new(
            bmux_plugin::PluginId::new(declaration.id.as_str()).unwrap(),
            bmux_plugin_sdk::HostConnectionInfo {
                config_dir: root.path().join("config").to_string_lossy().into_owned(),
                config_dir_candidates: Vec::new(),
                runtime_dir: root.path().join("runtime").to_string_lossy().into_owned(),
                data_dir: root.path().join("data").to_string_lossy().into_owned(),
                state_dir: root.path().join("state").to_string_lossy().into_owned(),
            },
            services.clone(),
            vec![cap],
            BTreeMap::new(),
            None,
        )
        .unwrap();
        let builtins = Arc::new(switchy_thread::sync::OnceLock::new());
        assert!(builtins.set(Arc::new(primitives)).is_ok());
        let instance = bmux_plugin_runtime::InstanceScope::new(PluginRuntimeScopeId::new());
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        let port = KernelServices {
            declaration: Arc::new(declaration),
            instance: instance.id(),
            authority: None,
            services: services.into(),
            builtins,
            command_route: None,
            runtime: test_runtime(),
        };
        let key = bmux_plugin_sdk::StorageKey::new("owned-value").unwrap();
        let set = bmux_plugin_sdk::encode_service_message(
            &bmux_plugin_sdk::StorageSetRequest::new(key.clone(), vec![4, 8]),
        )
        .unwrap();
        port.invoke(
            &invocation,
            bmux_plugin_sdk::HostServiceRequest::new(
                "bmux.storage",
                bmux_plugin_sdk::ServiceKind::Command,
                "storage-command/v1",
                "set",
                &set,
            ),
        )
        .unwrap();
        let get =
            bmux_plugin_sdk::encode_service_message(&bmux_plugin_sdk::StorageGetRequest::new(key))
                .unwrap();
        let bytes = port
            .invoke(
                &invocation,
                bmux_plugin_sdk::HostServiceRequest::new(
                    "bmux.storage",
                    bmux_plugin_sdk::ServiceKind::Query,
                    "storage-query/v1",
                    "get",
                    &get,
                ),
            )
            .unwrap();
        drop(port);
        let value: bmux_plugin_sdk::StorageGetResponse =
            bmux_plugin_sdk::decode_service_message(&bytes).unwrap();
        assert_eq!(value.value, Some(vec![4, 8]));
        invocation.close().unwrap();
        invocation.finish().unwrap();
    }

    #[test]
    fn nested_command_cannot_use_cached_builtin_or_missing_parent_as_authority() {
        use bmux_plugin_sdk::HostServiceDispatch;
        let owner = bmux_plugin_runtime::InstanceScope::new(PluginRuntimeScopeId::new());
        let activation = owner
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        let mut declaration = declaration();
        declaration
            .required_capabilities
            .insert(HostScope::new(bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY).unwrap());
        let (route, _lifetime, mut requests) =
            crate::runtime::plugin_kernel::CommandDispatch::channel();
        let port = KernelServices {
            declaration: Arc::new(declaration),
            instance: owner.id(),
            authority: None,
            services: Vec::new().into(),
            builtins: Arc::new(switchy_thread::sync::OnceLock::new()),
            command_route: Some(route),
            runtime: test_runtime(),
        };
        let result = port.invoke(
            &invocation,
            bmux_plugin_sdk::HostServiceRequest::new(
                bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY,
                bmux_plugin_sdk::ServiceKind::Command,
                bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1,
                bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1,
                &[],
            ),
        );
        drop(port);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("live callback dependency")
        );
        assert!(
            requests.try_recv().is_err(),
            "missing ancestry must dispatch no request"
        );
        invocation.close().unwrap();
        invocation.finish().unwrap();
        activation.close().unwrap();
        activation.finish().unwrap();
        owner.close().unwrap();
        owner.finish().unwrap();
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn command_route_service_calls_carry_the_bound_declaration_identity() {
        let owner = bmux_plugin_runtime::InstanceScope::new(PluginRuntimeScopeId::new());
        let activation = owner
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        let mut declaration = declaration();
        declaration
            .required_capabilities
            .insert(HostScope::new("example.status.write").unwrap());
        let (route, _lifetime, mut requests) =
            crate::runtime::plugin_kernel::CommandDispatch::channel();
        let port = KernelServices {
            declaration: Arc::new(declaration),
            instance: owner.id(),
            authority: None,
            services: Vec::new().into(),
            builtins: Arc::new(switchy_thread::sync::OnceLock::new()),
            command_route: Some(route),
            runtime: test_runtime(),
        };
        let scope = invocation.clone();
        let worker = switchy_async::task::spawn_blocking(move || {
            port.invoke(
                &scope,
                bmux_plugin_sdk::HostServiceRequest::new(
                    "example.status.write",
                    bmux_plugin_sdk::ServiceKind::Command,
                    "example.status/v1",
                    "set",
                    b"item",
                ),
            )
        });
        let negotiated = bmux_ipc::NegotiatedProtocol {
            wire_epoch: 0,
            revision: 0,
            capabilities: vec![bmux_ipc::CAPABILITY_SERVICE_CALLER_PLUGIN_V1.to_string()],
        };
        let wire = {
            let request = requests.recv().await.expect("selected request");
            let wire = request.wire_request(Some(&negotiated));
            request.respond(Ok(bmux_ipc::Response::Ok(
                bmux_ipc::ResponsePayload::ServiceInvoked {
                    payload: Vec::new(),
                },
            )));
            wire
        };
        // The identity is the declaration bound to the admitted instance.
        assert!(
            matches!(
                &wire,
                bmux_ipc::Request::InvokeServiceAsPlugin { caller_plugin_id, payload, .. }
                    if caller_plugin_id == "example.owner" && payload == b"item"
            ),
            "selected command calls must be attributed to the bound plugin: {wire:?}"
        );
        worker.await.unwrap().unwrap();
        invocation.close().unwrap();
        invocation.finish().unwrap();
        activation.close().unwrap();
        activation.finish().unwrap();
        owner.close().unwrap();
        owner.finish().unwrap();
    }

    #[test]
    fn undeclared_capability_is_rejected_before_any_kernel_effect() {
        let owner = bmux_plugin_runtime::InstanceScope::new(PluginRuntimeScopeId::new());
        let activation = owner
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        let port = KernelServices {
            declaration: Arc::new(declaration()),
            instance: owner.id(),
            authority: None,
            services: Vec::new().into(),
            builtins: Arc::new(switchy_thread::sync::OnceLock::new()),
            command_route: None,
            runtime: test_runtime(),
        };
        let error = port
            .invoke(
                &invocation,
                bmux_plugin_sdk::HostServiceRequest::new(
                    "example.query",
                    bmux_plugin_sdk::ServiceKind::Query,
                    "example.interface/v1",
                    "read",
                    &[],
                ),
            )
            .unwrap_err();
        drop(port);
        assert!(error.to_string().contains("not declared by caller"));
        assert!(matches!(
            error,
            bmux_plugin_sdk::PluginError::RejectedBeforeDispatch { .. }
        ));
    }

    /// A plugin's asynchronous host call with `timeout`, inside a client request
    /// that has `client` left, served by a provider that takes `serving` (`None`:
    /// never answers): what it came to, how long it waited on the paused clock,
    /// the time the provider saw it had left, and the real time all this took.
    async fn timed_host_call(
        serving: Option<std::time::Duration>,
        timeout: Option<std::time::Duration>,
        client: Option<std::time::Duration>,
    ) -> (
        bmux_plugin_sdk::Result<Vec<u8>>,
        std::time::Duration,
        Option<std::time::Duration>,
        std::time::Duration,
    ) {
        let real_start = switchy_time::instant_now();
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let server = bmux_server::BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        let seen = Arc::new(switchy_thread::sync::Mutex::new(None));
        let observed = Arc::clone(&seen);
        server
            .register_service_handler(
                "example.slow",
                bmux_ipc::InvokeServiceKind::Query,
                "slow/v1",
                "read",
                move |_, context, _| {
                    *observed.lock().unwrap() = context
                        .request_deadline()
                        .map(|deadline| deadline.duration_since(switchy_time::instant_now()));
                    async move {
                        match serving {
                            Some(serving) => switchy_async::time::sleep(serving).await,
                            None => std::future::pending().await,
                        }
                        Ok(b"served".to_vec())
                    }
                },
            )
            .unwrap();
        let owner = bmux_plugin_runtime::InstanceScope::new(PluginRuntimeScopeId::new());
        let activation = owner
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        let caller = bmux_plugin::PluginManifest::from_toml_str(
            "id='example.owner'\nname='Owner'\nversion='1.0.0'\n\
            required_capabilities=['example.slow']\n",
        )
        .unwrap()
        .to_declaration()
        .unwrap();
        let context = server
            .host_service_context()
            .with_request_deadline(client.map(|remaining| switchy_time::instant_now() + remaining));
        let request = bmux_plugin_sdk::HostServiceOwnedRequest::new(
            "example.slow",
            bmux_plugin_sdk::ServiceKind::Query,
            "slow/v1",
            "read",
            Vec::new(),
        )
        .with_timeout(timeout);
        let started = switchy_async::time::Instant::now();
        let reply = KernelServices {
            declaration: Arc::new(caller),
            instance: owner.id(),
            authority: Some(
                crate::runtime::plugin_kernel::AuthenticatedServiceInvocation::new(context),
            ),
            services: Vec::new().into(),
            builtins: Arc::new(switchy_thread::sync::OnceLock::new()),
            command_route: None,
            runtime: test_runtime(),
        }
        .invoke_owned(invocation, request)
        .await;
        let deadline = *seen.lock().unwrap();
        (reply, started.elapsed(), deadline, real_start.elapsed())
    }

    /// `actual` is what remained of `limit` at some point of a test that has run for `real`:
    /// deadlines are read from the real clock, however slow this machine is, while waits pass
    /// on the paused one, whose timers fire up to a millisecond late.
    #[track_caller]
    fn assert_rest_of(
        limit: std::time::Duration,
        real: std::time::Duration,
        actual: std::time::Duration,
    ) {
        let late = std::time::Duration::from_millis(2);
        assert!(
            (limit.saturating_sub(real)..=limit + late).contains(&actual),
            "{actual:?} is not what remained of {limit:?} within {real:?}"
        );
    }

    #[switchy_async::test(start_paused = true)]
    async fn an_async_host_call_waits_as_long_as_its_own_timeout_allows() {
        let seconds = std::time::Duration::from_secs;
        // Longer than the 30 s a call that sets no timeout gets.
        let (reply, took, deadline, real) =
            timed_host_call(Some(seconds(45)), Some(seconds(600)), None).await;
        assert_eq!(reply.unwrap(), b"served");
        assert!(took >= seconds(45), "{took:?}");
        let deadline = deadline.expect("the provider sees the deadline");
        assert_rest_of(seconds(600), real, deadline);
    }

    #[switchy_async::test(start_paused = true)]
    async fn an_async_host_call_nobody_answers_ends_at_the_tightest_limit() {
        let seconds = std::time::Duration::from_secs;
        for (timeout, client, limit) in [
            (Some(12), None, 12),
            // The client request's own deadline is only ever tightened.
            (Some(600), Some(25), 25),
            (Some(12), Some(25), 12),
            (None, Some(25), 25),
        ] {
            let (reply, took, deadline, real) =
                timed_host_call(None, timeout.map(seconds), client.map(seconds)).await;
            assert!(
                matches!(reply, Err(bmux_plugin_sdk::PluginError::HostTimeout { .. })),
                "{reply:?}"
            );
            assert_rest_of(seconds(limit), real, took);
            let deadline = deadline.expect("the provider sees the deadline");
            assert_rest_of(seconds(limit), real, deadline);
        }
        // Neither sets a limit: the host's default, which is no deadline.
        let (reply, took, deadline, _) = timed_host_call(None, None, None).await;
        assert!(
            matches!(reply, Err(bmux_plugin_sdk::PluginError::HostTimeout { .. })),
            "{reply:?}"
        );
        assert_rest_of(seconds(30), std::time::Duration::ZERO, took);
        assert_eq!(deadline, None);
    }

    /// A call whose invocation stopped admitting work between its caller's
    /// check and dispatch (an activation's setup invocation closing as the
    /// activation settles) is refused with the typed pre-dispatch rejection.
    /// A dynamic caller's port reports that to the plugin as an error and stays
    /// healthy; an untyped failure would poison the port and fail the plugin's
    /// deactivation later.
    #[test]
    fn a_closed_invocation_is_rejected_before_dispatch() {
        let owner = bmux_plugin_runtime::InstanceScope::new(PluginRuntimeScopeId::new());
        let activation = owner
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        invocation.close().unwrap();
        let port = KernelServices {
            declaration: Arc::new(declaration()),
            instance: owner.id(),
            authority: None,
            services: Vec::new().into(),
            builtins: Arc::new(switchy_thread::sync::OnceLock::new()),
            command_route: None,
            runtime: test_runtime(),
        };
        let error = port
            .invoke(
                &invocation,
                bmux_plugin_sdk::HostServiceRequest::new(
                    "example.read",
                    bmux_plugin_sdk::ServiceKind::Query,
                    "example.interface/v1",
                    "read",
                    &[],
                ),
            )
            .unwrap_err();
        drop(port);
        assert!(
            matches!(
                error,
                bmux_plugin_sdk::PluginError::RejectedBeforeDispatch { .. }
            ),
            "{error:?}"
        );
        invocation.finish().unwrap();
        activation.close().unwrap();
        activation.finish().unwrap();
        owner.close().unwrap();
        owner.finish().unwrap();
    }

    #[test]
    fn provider_reentry_requires_declared_reentrant_query_operation() {
        let manifest = "id='example.owner'\nname='Owner'\nversion='1.0.0'\n\
            provided_capabilities=['example.read','example.write']\n\
            [[services]]\ncapability='example.read'\nkind='query'\ninterface_id='identity/v1'\n\
            reentrant_operations=['provenance']\n\
            [[services]]\ncapability='example.write'\nkind='command'\ninterface_id='commands/v1'\n";
        let declaration = bmux_plugin::PluginManifest::from_toml_str(manifest)
            .unwrap()
            .to_declaration()
            .unwrap();
        let request = |capability: &str, kind, interface: &str, operation: &str| {
            bmux_plugin_sdk::ServiceRequest {
                caller_plugin_id: "example.caller".into(),
                service: bmux_plugin_sdk::RegisteredService {
                    capability: bmux_plugin_sdk::HostScope::new(capability).unwrap(),
                    kind,
                    interface_id: interface.into(),
                    provider: bmux_plugin_sdk::ProviderId::Plugin("example.owner".into()),
                },
                operation: operation.into(),
                payload: Vec::new(),
            }
        };
        let query = bmux_plugin_sdk::ServiceKind::Query;
        assert_eq!(
            provider_reentry(
                &declaration,
                &request("example.read", query, "identity/v1", "provenance")
            ),
            bmux_plugin::CallbackReentry::AllowQuery
        );
        for denied in [
            request("example.read", query, "identity/v1", "principal"),
            request("example.read", query, "other/v1", "provenance"),
            request("example.write", query, "identity/v1", "provenance"),
            request(
                "example.read",
                bmux_plugin_sdk::ServiceKind::Command,
                "identity/v1",
                "provenance",
            ),
        ] {
            assert_eq!(
                provider_reentry(&declaration, &denied),
                bmux_plugin::CallbackReentry::Reject
            );
        }
        // Manifests that never mention the marker keep default rejection.
        assert_eq!(
            provider_reentry(
                &self::declaration(),
                &request("example.read", query, "identity/v1", "provenance")
            ),
            bmux_plugin::CallbackReentry::Reject
        );
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bundled_static_direct_async_invoke_avoids_callback_pool_and_nested_threads() {
        use bmux_plugin_sdk::definition::{
            ComponentRole, PluginDefinition, PluginInstance, PluginMetadata,
        };
        use bmux_plugin_sdk::{
            HostConnectionInfo, NativeServiceContext, ProviderId, RegisteredService, ServiceKind,
            ServiceRequest, ServiceResponse,
        };

        struct StaticAsyncAuthor {
            instance: bmux_plugin_sdk::definition::LoadedInstanceId,
        }
        impl PluginInstance for StaticAsyncAuthor {
            fn invoke(
                &self,
                call: bmux_plugin_sdk::definition::PluginCallContext,
                context: NativeServiceContext,
            ) -> bmux_plugin_sdk::PluginFuture<'_, bmux_plugin_sdk::PluginResult<ServiceResponse>>
            {
                Box::pin(async move {
                    let _entry = call
                        .callback_execution
                        .as_ref()
                        .expect("callback execution bound")
                        .enter_adapter_entry(self.instance)?;
                    let thread_name = switchy_thread::thread::current()
                        .name()
                        .unwrap_or("")
                        .to_string();
                    assert!(
                        !thread_name.starts_with("bmux-host-callback"),
                        "static bundled service should run directly on Tokio runtime, not {thread_name}"
                    );
                    let reply = call
                        .host_services
                        .as_ref()
                        .expect("host services bound")
                        .call_service_async(bmux_plugin_sdk::HostServiceOwnedRequest::new(
                            "example.downstream",
                            ServiceKind::Query,
                            "downstream/v1",
                            "read",
                            context.request.payload,
                        ))
                        .await
                        .map_err(|err| {
                            bmux_plugin_sdk::PluginCommandError::new(1, err.to_string())
                        })?;
                    Ok(ServiceResponse::ok(reply))
                })
            }
        }

        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let server = bmux_server::BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        server
            .register_service_handler(
                "example.downstream",
                bmux_ipc::InvokeServiceKind::Query,
                "downstream/v1",
                "read",
                |_, _, payload| async move {
                    let thread_name = switchy_thread::thread::current().name().unwrap_or("").to_string();
                    assert!(
                        !thread_name.starts_with("bmux-host-callback"),
                        "nested async service call should not run on callback pool thread: {thread_name}"
                    );
                    let mut out = b"ok:".to_vec();
                    out.extend_from_slice(&payload);
                    Ok(out)
                },
            )
            .unwrap();

        let manifest = bmux_plugin::PluginManifest::from_toml_str(
            "id='example.static-async'\nname='StaticAsync'\nversion='1.0.0'\n\
            required_capabilities=['example.downstream']\n\
            provided_capabilities=['example.upstream']\n",
        )
        .unwrap();
        let decl = manifest.to_declaration().unwrap();
        let artifact = bmux_plugin::DefinitionArtifact::from_definition(PluginDefinition::new(
            PluginMetadata {
                plugin_id: "example.static-async".into(),
                version: "1.0.0".into(),
                roles: vec![ComponentRole::Backend],
                required_capabilities: vec!["example.downstream".into()],
                contracts: vec![],
                manifest_toml: None,
            },
            |ctx: bmux_plugin_sdk::definition::PluginCreateContext| {
                Ok(Arc::new(StaticAsyncAuthor {
                    instance: ctx.instance,
                }) as Arc<dyn PluginInstance>)
            },
        ));
        let execution = artifact
            .create(
                PluginRuntimeScopeId::new(),
                ComponentRole::Backend,
                &["example.downstream".to_string()],
            )
            .unwrap();
        execution
            .bind_callback_runtime(switchy_async::runtime::Handle::current())
            .unwrap();
        let native_lifecycle: NativeLifecycleContext = serde_json::from_value(serde_json::json!({
            "plugin_id": "example.static-async",
            "host": crate::runtime::plugin_runtime::plugin_host_metadata(),
            "connection": {
                "config_dir": "/selected/config",
                "runtime_dir": "/selected/runtime",
                "data_dir": "/selected/data",
                "state_dir": "/selected/state"
            }
        }))
        .unwrap();
        let act_id = execution
            .begin_activation(
                native_lifecycle.clone(),
                bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent,
            )
            .unwrap();
        assert!(matches!(
            ProductionPlugin::observe(&execution, act_id).await.unwrap(),
            NativeOutcome::Unit
        ));

        let registered = bmux_plugin::RegisteredPlugin {
            manifest,
            declaration: decl.clone(),
            manifest_path: directory.path().join("plugin.toml"),
            search_root: directory.path().to_path_buf(),
            bundled_static: true,
            installed: false,
            frontend: None,
        };
        let plugin = ProductionPlugin {
            calls: std::sync::Arc::default(),
            events: std::sync::Arc::default(),
            own_calls: std::sync::Arc::default(),
            process_runtime: None,
            registered,
            declaration: decl.clone(),
            declaration_arc: Arc::new(decl),
            required_capabilities: [].into(),
            provided_capabilities: [].into(),
            backend: Backend::Scoped(Arc::clone(&execution)),
            active: Arc::new(switchy_thread::sync::atomic::AtomicBool::new(true)),
            kernel_grant: None,
            lifecycle_authority: Arc::new(switchy_thread::sync::OnceLock::new()),
            builtins: Arc::new(switchy_thread::sync::OnceLock::new()),
            services: Arc::new(switchy_thread::sync::OnceLock::new()),
        };

        let authority = crate::runtime::plugin_kernel::AuthenticatedServiceInvocation::new(
            server.host_service_context(),
        );
        assert!(plugin.can_dispatch_direct_async(&authority));

        // The host's calls resolve in one list, which follows the host's
        // plugins while this instance runs.
        plugin.advertise(&Arc::default());
        assert!(plugin.services.get().is_none(), "bound by its activation");
        let selected = plugin.advertised(&[]);
        plugin.advertise(&Arc::from([RegisteredService {
            capability: HostScope::new("example.later").unwrap(),
            kind: ServiceKind::Query,
            interface_id: "later/v1".into(),
            provider: ProviderId::Plugin("example.later".into()),
        }]));
        assert_eq!(selected.get()[0].interface_id, "later/v1");

        let service_ctx = NativeServiceContext {
            plugin_id: "example.static-async".into(),
            request: ServiceRequest {
                caller_plugin_id: "bmux.core".into(),
                service: RegisteredService {
                    capability: HostScope::new("example.upstream").unwrap(),
                    kind: ServiceKind::Query,
                    interface_id: "upstream/v1".into(),
                    provider: ProviderId::Plugin("example.static-async".into()),
                },
                operation: "run".into(),
                payload: b"hello".to_vec(),
            },
            required_capabilities: ["example.downstream".into()].into(),
            provided_capabilities: ["example.upstream".into()].into(),
            services: [RegisteredService {
                capability: HostScope::new("example.downstream").unwrap(),
                kind: ServiceKind::Query,
                interface_id: "downstream/v1".into(),
                provider: ProviderId::Plugin("example.downstream".into()),
            }]
            .into(),
            available_capabilities: ["example.downstream".into()].into(),
            enabled_plugins: ["example.static-async".into()].into(),
            plugin_search_roots: [].into(),
            host: crate::runtime::plugin_runtime::plugin_host_metadata(),
            connection: HostConnectionInfo {
                config_dir: "/selected/config".into(),
                config_dir_candidates: Vec::new(),
                runtime_dir: "/selected/runtime".into(),
                data_dir: "/selected/data".into(),
                state_dir: "/selected/state".into(),
            },
            settings: None,
            plugin_settings_map: BTreeMap::new().into(),
            caller_client_id: None,
            cancellation: bmux_plugin_sdk::CancellationToken::none(),
            host_kernel_bridge: None,
            host_service_port: None,
        };

        let response = plugin.invoke_service(service_ctx, authority).await.unwrap();
        assert_eq!(response.error, None);
        assert_eq!(response.payload, b"ok:hello");

        let deact_id = execution
            .begin_deactivation(native_lifecycle)
            .await
            .unwrap();
        assert!(matches!(
            ProductionPlugin::observe_with_cleanup(&execution, deact_id, true)
                .await
                .unwrap(),
            NativeOutcome::Unit
        ));
        execution.destroy().await.unwrap();
    }
}
