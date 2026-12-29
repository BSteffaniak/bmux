use super::*;
use crate::runtime::plugin_runtime::{
    SelectedCommandStateGuard, build_runtime_command_state, load_plugin, plugin_command_context,
    plugin_host_metadata, register_bundled_definition,
};
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_plugin_runtime::ActivationScope;
use bmux_plugin_sdk::definition::{
    ActivationCapabilities, CommandOutcome, ComponentRole, PluginCallContext, PluginDefinition,
    PluginFuture, PluginInstance, PluginLifecycleContext, PluginMetadata, PluginResult,
};

/// An attach-side value minted from one frontend activation.
struct HostToken(ActivationScope);

type Held = Arc<Mutex<Option<HostToken>>>;

struct Probe(Held);
impl PluginInstance for Probe {
    fn activate(&self, context: PluginLifecycleContext) -> PluginFuture<'_, PluginResult<()>> {
        let held = self.0.clone();
        Box::pin(async move {
            let token = context.capabilities.take::<HostToken>()?;
            *held.lock().unwrap() = Some(token);
            Ok(())
        })
    }
    fn command(
        &self,
        _: PluginCallContext,
        _: bmux_plugin_sdk::NativeCommandContext,
    ) -> PluginFuture<'_, CommandOutcome> {
        // Later commands reuse the activation's capability; no rebinding.
        let live = self
            .0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|token| token.0.try_admit().is_ok());
        Box::pin(async move {
            CommandOutcome {
                exit_code: i32::from(!live),
                error: None,
                metadata: BTreeMap::new(),
            }
        })
    }
    fn deactivate(&self, _: PluginLifecycleContext) -> PluginFuture<'_, PluginResult<()>> {
        self.0.lock().unwrap().take();
        Box::pin(async { Ok(()) })
    }
}

fn register(role: &str) -> (bmux_plugin::PluginRegistry, String, Held) {
    let plugin_id = format!("example.frontend-{}", switchy_uuid::Uuid::new_v4());
    let manifest = format!(
        "id='{plugin_id}'\nname='Frontend probe'\nversion='1.0.0'\ncomponent_roles=['{role}']\n"
    );
    let held: Held = Arc::default();
    let factory_held = held.clone();
    let roles = vec![if role == "frontend" {
        ComponentRole::Frontend
    } else {
        ComponentRole::Backend
    }];
    let definition = PluginDefinition::new(
        PluginMetadata {
            plugin_id: plugin_id.clone(),
            version: "1.0.0".into(),
            roles,
            required_capabilities: Vec::new(),
            contracts: Vec::new(),
            manifest_toml: Some(manifest),
        },
        move |_| Ok(Arc::new(Probe(factory_held.clone())) as Arc<dyn PluginInstance>),
    );
    let embedded = register_bundled_definition(&plugin_id, definition).unwrap();
    let mut registry = bmux_plugin::PluginRegistry::new();
    registry.register_bundled_manifest(&embedded).unwrap();
    (registry, plugin_id, held)
}

fn command_context(
    state: &RuntimeCommandState,
    plugin: &bmux_plugin::RegisteredPlugin,
) -> NativeCommandContext {
    plugin_command_context(
        &state.config,
        &state.paths,
        &plugin.declaration,
        "show",
        &[],
        Vec::new(),
        Vec::new(),
        vec![plugin.declaration.id.as_str().to_string()],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        bmux_plugin_sdk::NativeCommandInvocationSource::AttachKeybinding,
    )
}

fn with_runtime(test: impl FnOnce(crate::runtime_owner::RuntimeOwner, ConfigPaths)) {
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let driver = crate::runtime_owner::RuntimeDriver::new(runtime).unwrap();
    let owner = driver.owner();
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = ConfigPaths::new(
        root.path().join("config"),
        root.path().join("runtime"),
        root.path().join("data"),
        root.path().join("state"),
    );
    test(owner.clone(), paths);
    drop(owner);
    driver.shutdown().unwrap();
}

#[test]
fn owner_binds_actual_activation_once_and_releases_it_on_deactivation() {
    with_runtime(|owner, paths| {
        let (registry, plugin_id, held) = register("frontend");
        let state = build_runtime_command_state(
            BmuxConfig::default(),
            paths,
            Arc::new(registry),
            Some(&owner),
        )
        .unwrap();
        let bound: Arc<Mutex<Vec<ActivationScope>>> = Arc::default();
        let retained = bound.clone();
        let frontends = Arc::new(OwnedFrontends::new(Arc::new(
            move |scope: &ActivationScope, capabilities: &ActivationCapabilities| {
                retained.lock().unwrap().push(scope.clone());
                capabilities
                    .insert(HostToken(scope.clone()))
                    .map_err(|error| bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: error.message,
                    })
            },
        )));
        let worker_frontends = frontends.clone();
        let worker_state = state;
        let worker_id = plugin_id.clone();
        owner.handle().block_on(async move {
            switchy_async::task::spawn_blocking(move || {
                let _selected = SelectedCommandStateGuard::enter(&worker_state);
                let plugin = worker_state.registry.get(&worker_id).unwrap();
                let context = command_context(&worker_state, plugin);
                for _ in 0..2 {
                    let instance = worker_frontends
                        .instance(plugin, &worker_state, &context)
                        .unwrap()
                        .expect("frontend-only plugin is host-owned");
                    let (status, _) = instance
                        .run_command_with_context_and_outcome("show", &[], Some(&context))
                        .unwrap();
                    assert_eq!(status, 0, "command sees the activation's capability");
                }
            })
            .await
            .unwrap();
        });
        assert!(frontends.contains(&plugin_id));
        let scopes = bound.lock().unwrap().clone();
        assert_eq!(scopes.len(), 1, "one activation for the owner's lifetime");
        // The binder received the loader's real activation, which the
        // component also holds.
        let held_id = held.lock().unwrap().as_ref().map(|token| token.0.id());
        assert_eq!(held_id, Some(scopes[0].id()));
        assert!(scopes[0].try_admit().is_ok());

        owner.handle().block_on(frontends.deactivate_all()).unwrap();
        assert!(!frontends.contains(&plugin_id));
        assert!(held.lock().unwrap().is_none(), "component released it");
        assert!(scopes[0].try_admit().is_err(), "host half revoked");
    });
}

#[test]
fn missing_host_binding_fails_explicitly_and_backends_are_not_owned() {
    with_runtime(|owner, paths| {
        let (registry, plugin_id, held) = register("frontend");
        let (backend_registry, backend_id, _) = register("backend");
        let state = build_runtime_command_state(
            BmuxConfig::default(),
            paths.clone(),
            Arc::new(registry),
            Some(&owner),
        )
        .unwrap();
        let backend_state = build_runtime_command_state(
            BmuxConfig::default(),
            paths,
            Arc::new(backend_registry),
            Some(&owner),
        )
        .unwrap();
        owner.handle().block_on(async move {
            switchy_async::task::spawn_blocking(move || {
                // A command-local load has no host binder: activation fails
                // explicitly instead of reaching any global channel.
                let selected = SelectedCommandStateGuard::enter(&state);
                let plugin = state.registry.get(&plugin_id).unwrap();
                let context = command_context(&state, plugin);
                let loaded = load_plugin(
                    plugin,
                    &plugin_host_metadata(),
                    &BTreeMap::new(),
                    &state.config,
                )
                .unwrap();
                let error = loaded
                    .run_command_with_context_and_outcome("show", &[], Some(&context))
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("not supplied by host"), "{error}");
                assert!(held.lock().unwrap().is_none());
                // The failed activation still owes explicit cleanup.
                let lifecycle = crate::runtime::plugin_runtime::command_lifecycle_context(
                    &state,
                    &plugin.declaration,
                );
                switchy_async::runtime::Handle::current()
                    .block_on(loaded.deactivate_async(&lifecycle))
                    .unwrap();

                // A host whose binder cannot supply the ports refuses the
                // frontend explicitly and caches nothing.
                let refusing = OwnedFrontends::new(Arc::new(
                    |_: &ActivationScope, _: &ActivationCapabilities| {
                        Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                            details: "attachment has no frontend surface".into(),
                        })
                    },
                ));
                let error = format!(
                    "{:#}",
                    refusing.instance(plugin, &state, &context).err().unwrap()
                );
                assert!(error.contains("no frontend surface"), "{error}");
                assert!(!refusing.contains(&plugin_id));
                drop(selected);

                let frontends = OwnedFrontends::new(Arc::new(
                    |_: &ActivationScope, _: &ActivationCapabilities| Ok(()),
                ));
                let _selected = SelectedCommandStateGuard::enter(&backend_state);
                let backend = backend_state.registry.get(&backend_id).unwrap();
                let context = command_context(&backend_state, backend);
                assert!(
                    frontends
                        .instance(backend, &backend_state, &context)
                        .unwrap()
                        .is_none()
                );
            })
            .await
            .unwrap();
        });
    });
}

const PROBE_STATE: bmux_plugin_sdk::PluginEventKind =
    bmux_plugin_sdk::PluginEventKind::from_static("example.frontend/probe-state");

/// A host port the owner offers its frontends.
struct OfferedPort(u32);

/// Publishes into the bus its activation was handed and holds the host port
/// it was offered.
struct HandleProbe(Arc<Mutex<Option<u32>>>);
impl PluginInstance for HandleProbe {
    fn activate(&self, context: PluginLifecycleContext) -> PluginFuture<'_, PluginResult<()>> {
        let held = self.0.clone();
        Box::pin(async move {
            let bus = bmux_plugin::take_activation_event_bus(&context.capabilities)?;
            bus.publish_state(&PROBE_STATE, 7_u32).map_err(|error| {
                bmux_plugin_sdk::PluginCommandError::unavailable(error.to_string())
            })?;
            let OfferedPort(port) = context.capabilities.take::<OfferedPort>()?;
            *held.lock().unwrap() = Some(port);
            Ok(())
        })
    }
    fn command(
        &self,
        _: PluginCallContext,
        _: bmux_plugin_sdk::NativeCommandContext,
    ) -> PluginFuture<'_, CommandOutcome> {
        Box::pin(async { CommandOutcome::from(PluginResult::Ok(0)) })
    }
}

#[test]
fn owner_offers_its_event_bus_and_host_ports_to_frontends() {
    with_runtime(|owner, paths| {
        let plugin_id = format!("example.frontend-{}", switchy_uuid::Uuid::new_v4());
        let manifest = format!(
            "id='{plugin_id}'\nname='Frontend probe'\nversion='1.0.0'\ncomponent_roles=['frontend']\n"
        );
        let held: Arc<Mutex<Option<u32>>> = Arc::default();
        let factory_held = held.clone();
        let definition = PluginDefinition::new(
            PluginMetadata {
                plugin_id: plugin_id.clone(),
                version: "1.0.0".into(),
                roles: vec![ComponentRole::Frontend],
                required_capabilities: Vec::new(),
                contracts: Vec::new(),
                manifest_toml: Some(manifest),
            },
            move |_| Ok(Arc::new(HandleProbe(factory_held.clone())) as Arc<dyn PluginInstance>),
        );
        let embedded = register_bundled_definition(&plugin_id, definition).unwrap();
        let mut registry = bmux_plugin::PluginRegistry::new();
        registry.register_bundled_manifest(&embedded).unwrap();
        let state = build_runtime_command_state(
            BmuxConfig::default(),
            paths,
            Arc::new(registry),
            Some(&owner),
        )
        .unwrap();

        let events = Arc::new(bmux_plugin::EventBus::new());
        let _channel = events.register_state_channel::<u32>(PROBE_STATE, 0);
        let frontends = Arc::new(
            OwnedFrontends::new(Arc::new(
                |_: &ActivationScope, _: &ActivationCapabilities| Ok(()),
            ))
            .with_host_handles(
                events.clone(),
                Arc::new(
                    |_: &ActivationScope, capabilities: &ActivationCapabilities| {
                        capabilities.insert(OfferedPort(9)).map_err(|error| {
                            bmux_plugin_sdk::PluginError::ServiceProtocol {
                                details: error.message,
                            }
                        })
                    },
                ),
            ),
        );
        let worker_frontends = frontends.clone();
        let worker_state = state;
        owner.handle().block_on(async move {
            switchy_async::task::spawn_blocking(move || {
                let _selected = SelectedCommandStateGuard::enter(&worker_state);
                let plugin = worker_state.registry.get(&plugin_id).unwrap();
                let context = command_context(&worker_state, plugin);
                worker_frontends
                    .instance(plugin, &worker_state, &context)
                    .unwrap()
                    .expect("frontend-only plugin is host-owned");
            })
            .await
            .unwrap();
        });
        let (published, _) = events.subscribe_state::<u32>(&PROBE_STATE).unwrap();
        assert_eq!(*published, 7, "frontend published on the owner's bus");
        assert_eq!(
            *held.lock().unwrap(),
            Some(9),
            "frontend received the owner's host port"
        );

        owner.handle().block_on(frontends.deactivate_all()).unwrap();
    });
}

/// Records the component it was created as; commands succeed.
struct RoleProbe;
impl PluginInstance for RoleProbe {
    fn command(
        &self,
        _: PluginCallContext,
        _: bmux_plugin_sdk::NativeCommandContext,
    ) -> PluginFuture<'_, CommandOutcome> {
        Box::pin(async { CommandOutcome::from(PluginResult::Ok(0)) })
    }
}

#[test]
fn host_instance_commands_keep_the_frontend_of_a_dual_role_plugin() {
    with_runtime(|owner, paths| {
        let plugin_id = format!("example.dual-{}", switchy_uuid::Uuid::new_v4());
        let manifest = format!(
            "id='{plugin_id}'\nname='Dual probe'\nversion='1.0.0'\n\
             component_roles=['backend','frontend']\n\
             [[commands]]\nname='pick'\nsummary='pick'\nexecution='caller_process'\nhost_instance=true\n\
             [[commands]]\nname='show'\nsummary='show'\nexecution='caller_process'\n"
        );
        let created: Arc<Mutex<Vec<ComponentRole>>> = Arc::default();
        let factory_created = created.clone();
        let definition = PluginDefinition::new(
            PluginMetadata {
                plugin_id: plugin_id.clone(),
                version: "1.0.0".into(),
                roles: vec![ComponentRole::Backend, ComponentRole::Frontend],
                required_capabilities: Vec::new(),
                contracts: Vec::new(),
                manifest_toml: Some(manifest),
            },
            move |scope: bmux_plugin_sdk::definition::PluginCreateContext| {
                factory_created.lock().unwrap().push(scope.role);
                Ok(Arc::new(RoleProbe) as Arc<dyn PluginInstance>)
            },
        );
        let embedded = register_bundled_definition(&plugin_id, definition).unwrap();
        let mut registry = bmux_plugin::PluginRegistry::new();
        registry.register_bundled_manifest(&embedded).unwrap();
        let state = build_runtime_command_state(
            BmuxConfig::default(),
            paths,
            Arc::new(registry),
            Some(&owner),
        )
        .unwrap();
        let frontends = Arc::new(OwnedFrontends::new(Arc::new(
            |_: &ActivationScope, _: &ActivationCapabilities| Ok(()),
        )));
        let worker_frontends = frontends.clone();
        let worker_state = state;
        let worker_id = plugin_id.clone();
        owner.handle().block_on(async move {
            switchy_async::task::spawn_blocking(move || {
                let _selected = SelectedCommandStateGuard::enter(&worker_state);
                let plugin = worker_state.registry.get(&worker_id).unwrap();
                let mut context = command_context(&worker_state, plugin);
                // Commands without the declaration keep a fresh instance.
                assert!(
                    worker_frontends
                        .instance(plugin, &worker_state, &context)
                        .unwrap()
                        .is_none()
                );
                context.command = "pick".into();
                for _ in 0..2 {
                    worker_frontends
                        .instance(plugin, &worker_state, &context)
                        .unwrap()
                        .expect("a host-instance command runs on the kept instance");
                }
            })
            .await
            .unwrap();
        });
        assert!(frontends.contains(&plugin_id));
        assert_eq!(
            *created.lock().unwrap(),
            vec![ComponentRole::Frontend],
            "one instance, created as the plugin's frontend component"
        );
        owner.handle().block_on(frontends.deactivate_all()).unwrap();
        assert!(!frontends.contains(&plugin_id));
    });
}

#[test]
fn dropped_owner_still_deactivates_its_instances() {
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let driver = crate::runtime_owner::RuntimeDriver::new(runtime).unwrap();
    let owner = driver.owner();
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = ConfigPaths::new(
        root.path().join("config"),
        root.path().join("runtime"),
        root.path().join("data"),
        root.path().join("state"),
    );
    let (registry, plugin_id, held) = register("frontend");
    let state = build_runtime_command_state(
        BmuxConfig::default(),
        paths,
        Arc::new(registry),
        Some(&owner),
    )
    .unwrap();
    let frontends = OwnedFrontends::new(Arc::new(
        |scope: &ActivationScope, capabilities: &ActivationCapabilities| {
            capabilities
                .insert(HostToken(scope.clone()))
                .map_err(|error| bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: error.message,
                })
        },
    ));
    // An attachment cancelled mid-flight drops its owner from a runtime
    // worker without awaiting `deactivate_all`.
    owner.handle().block_on(async move {
        switchy_async::task::spawn_blocking(move || {
            let _selected = SelectedCommandStateGuard::enter(&state);
            let plugin = state.registry.get(&plugin_id).unwrap();
            let context = command_context(&state, plugin);
            frontends
                .instance(plugin, &state, &context)
                .unwrap()
                .expect("frontend-only plugin is host-owned");
            drop(frontends);
        })
        .await
        .unwrap();
    });
    drop(owner);
    // Without deactivation the instance stays active and pins the runtime
    // until shutdown abandons it.
    driver
        .shutdown_within(std::time::Duration::from_secs(10))
        .unwrap();
    assert!(
        held.lock().unwrap().is_none(),
        "the component was deactivated"
    );
}

/// Notes the plugin each warning names.
struct Warned(Arc<Mutex<Vec<String>>>);
impl switchy_log::registry::Layer for Warned {
    fn on_event(&self, event: &switchy_log::Event<'_>, _: switchy_log::registry::Scope<'_>) {
        struct PluginId<'a>(&'a mut Vec<String>);
        impl switchy_log::field::Visit for PluginId<'_> {
            fn record_debug(
                &mut self,
                field: &switchy_log::field::Field,
                value: &dyn std::fmt::Debug,
            ) {
                if field.name() == "plugin_id" {
                    self.0.push(format!("{value:?}"));
                }
            }
        }
        if event.metadata().level() == switchy_log::Level::WARN {
            event
                .fields()
                .record(&mut PluginId(&mut self.0.lock().unwrap()));
        }
    }
}

/// A command does without an event bus as a matter of course; a server that
/// activates a plugin without one says so, for the plugin's events are lost.
#[test]
fn only_a_server_reports_a_plugin_without_an_event_bus() {
    with_runtime(|owner, paths| {
        let plugin_id = format!("example.busless-{}", switchy_uuid::Uuid::new_v4());
        let manifest = format!("id='{plugin_id}'\nname='Busless'\nversion='1.0.0'\n");
        let definition = PluginDefinition::new(
            PluginMetadata {
                plugin_id: plugin_id.clone(),
                version: "1.0.0".into(),
                roles: vec![ComponentRole::Backend],
                required_capabilities: Vec::new(),
                contracts: Vec::new(),
                manifest_toml: Some(manifest),
            },
            |_| Ok(Arc::new(RoleProbe) as Arc<dyn PluginInstance>),
        );
        let embedded = register_bundled_definition(&plugin_id, definition).unwrap();
        let mut registry = bmux_plugin::PluginRegistry::new();
        registry.register_bundled_manifest(&embedded).unwrap();
        let state = build_runtime_command_state(
            BmuxConfig::default(),
            paths,
            Arc::new(registry),
            Some(&owner),
        )
        .unwrap();
        owner.handle().block_on(async move {
            switchy_async::task::spawn_blocking(move || {
                let _selected = SelectedCommandStateGuard::enter(&state);
                let plugin = state.registry.get(&plugin_id).unwrap();
                let load = || {
                    let host = plugin_host_metadata();
                    load_plugin(plugin, &host, &BTreeMap::new(), &state.config).unwrap()
                };
                let command = command_context(&state, plugin);
                let lifecycle = crate::runtime::plugin_runtime::command_lifecycle_context(
                    &state,
                    &plugin.declaration,
                );
                let runtime = switchy_async::runtime::Handle::current();
                let events = Arc::new(bmux_plugin::EventBus::new());
                let warnings = |activate: &dyn Fn(&ProductionPlugin), loaded: ProductionPlugin| {
                    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
                    let registry = switchy_log::registry::Registry::new(
                        switchy_log::filter::Filter::try_new("warn").unwrap(),
                        vec![Box::new(Warned(seen.clone()))],
                    );
                    switchy_log::with_default(registry, || activate(&loaded));
                    runtime
                        .block_on(loaded.deactivate_async(&lifecycle))
                        .unwrap();
                    std::mem::take(&mut *seen.lock().unwrap())
                };
                let serve = |loaded: &ProductionPlugin| {
                    runtime.block_on(loaded.activate_async(&lifecycle)).unwrap();
                };

                assert_eq!(warnings(&serve, load()), std::slice::from_ref(&plugin_id));
                let with_bus = load();
                with_bus
                    .bind_host_handles(
                        &events,
                        &(Arc::new(|_: &ActivationScope, _: &ActivationCapabilities| Ok(()))
                            as Arc<bmux_plugin::ActivationBinder>),
                    )
                    .unwrap();
                assert_eq!(warnings(&serve, with_bus), Vec::<String>::new());
                let run = |loaded: &ProductionPlugin| {
                    loaded
                        .run_command_with_context_and_outcome("show", &[], Some(&command))
                        .unwrap();
                };
                assert_eq!(warnings(&run, load()), Vec::<String>::new());
            })
            .await
            .unwrap();
        });
    });
}
