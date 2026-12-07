//! bmux pane-runtime plugin.
//!
//! Owns the concrete pane runtime and exposes it through typed services
//! plus the shared `SessionRuntimeManagerHandle` trait object.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_pane_runtime_plugin_api::export_schema,
            crate_path: ::bmux_pane_runtime_plugin_api,
        },
    }
}

use bmux_pane_runtime_plugin_api::{
    pane_runtime_events::{self, PaneEvent},
    pane_runtime_focus::{self, SessionFocusStateMap},
};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::definition::ComponentRole;
use bmux_plugin_sdk::host_points::extension_points::connections_v1 as connections;
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::{TypedServiceRegistrationContext, TypedServiceRegistry};
use bmux_snapshot_plugin_api::extension_points::participant_v1 as participant;
use std::collections::BTreeMap;

// Every module is loaded through `inject_yields_mod!`: under the simulator, each `.await` in
// it (and in the modules it declares) becomes a seeded point where another task may run.
// Natively it expands to the plain declaration. `tests/yields.rs` fails on async code no
// module or `#[switchy_async::inject_yields]` covers.
switchy_async::inject_yields_mod! { mod application_resurrection; }
switchy_async::inject_yields_mod! { mod atomic_state; }
switchy_async::inject_yields_mod! { mod capture_handshake; }
switchy_async::inject_yields_mod! { mod commands; }
switchy_async::inject_yields_mod! { mod dir_order; }
switchy_async::inject_yields_mod! { mod files; }
switchy_async::inject_yields_mod! { mod foreground; }
switchy_async::inject_yields_mod! { mod handlers; }
switchy_async::inject_yields_mod! { mod ids; }
switchy_async::inject_yields_mod! { pub mod observation; }
switchy_async::inject_yields_mod! { mod owner_state; }
switchy_async::inject_yields_mod! { mod padding; }
switchy_async::inject_yields_mod! { mod padding_api; }
switchy_async::inject_yields_mod! { mod platform; }
switchy_async::inject_yields_mod! { mod private_input; }
switchy_async::inject_yields_mod! { mod readiness; }
switchy_async::inject_yields_mod! { mod run_shared; }
switchy_async::inject_yields_mod! { mod runtime; }
#[cfg(feature = "simulator")]
pub use runtime::simulation;
switchy_async::inject_yields_mod! { mod snapshot; }
switchy_async::inject_yields_mod! { mod snapshot_v1_migration; }

#[cfg(test)]
mod retired_execution_tests;

#[cfg(test)]
mod contract_tests {
    #[test]
    fn declarations_carry_route_access_classes() {
        use bmux_plugin_sdk::RouteAccess;
        let services = super::PaneRuntimePlugin::provided_services().unwrap();
        let access = |interface: &str, operation: &str| {
            services
                .iter()
                .find(|service| service.interface_id == interface)
                .unwrap_or_else(|| panic!("{interface} is provided"))
                .access_for(operation)
        };
        assert_eq!(
            access("pane-runtime-state", "list-panes"),
            Some(RouteAccess::Observe)
        );
        assert_eq!(
            access("pane-runtime-commands", "split-pane"),
            Some(RouteAccess::Input)
        );
        assert_eq!(
            access("pane-runtime-commands", "set-client-write-permission"),
            Some(RouteAccess::OwnerLocal)
        );
        assert_eq!(
            access("pane-runtime-readiness-v1", "runtime-readiness"),
            Some(RouteAccess::OwnerLocal)
        );
        assert_eq!(
            access("pane-runtime-execution-v4", "status"),
            Some(RouteAccess::Observe)
        );
        assert!(services.iter().all(|service| {
            service.kind == bmux_plugin_sdk::ServiceKind::Event || service.access.is_some()
        }));
    }

    #[test]
    fn source_queries_are_discoverable_without_spawn_commands() {
        let services = super::PaneRuntimePlugin::provided_services().unwrap();
        let source_services: Vec<_> = services
            .iter()
            .filter(|service| service.capability.as_str() == "bmux.pane_runtime.spawn.v1")
            .collect();
        assert_ne!(source_services.len(), 0);
        assert!(source_services.iter().all(|service| {
            service.kind == bmux_plugin_sdk::ServiceKind::Query
                && service.interface_id == "pane-runtime-spawn-v1"
        }));
        assert!(
            source_services
                .iter()
                .all(|service| { service.access == Some(bmux_plugin_sdk::RouteAccess::Observe) })
        );
    }

    #[test]
    fn pointer_grid_exports_generated_command_interface() {
        let services = super::PaneRuntimePlugin::provided_services().unwrap();
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        assert!(services.iter().any(|service| service.interface_id
            == "pane-runtime-pointer-grid-v3"
            && service.capability.as_str() == "bmux.pane_runtime.pointer_grid.v1"
            && service.kind == bmux_plugin_sdk::ServiceKind::Command));
        assert!(manifest.services.iter().any(|service| service.interface_id
            == "pane-runtime-pointer-grid-v3"
            && service.kind == bmux_plugin_sdk::ServiceKind::Command));
    }

    #[test]
    fn readiness_commands_are_discoverable() {
        let services = super::PaneRuntimePlugin::provided_services().unwrap();
        assert!(services.iter().any(
            |service| service.interface_id == "pane-runtime-readiness-v1"
                && service.capability.as_str() == "bmux.pane_runtime.write"
                && service.kind == bmux_plugin_sdk::ServiceKind::Command
        ));
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        assert!(
            manifest
                .services
                .iter()
                .any(|service| service.interface_id == "pane-runtime-readiness-v1")
        );
    }

    #[test]
    fn only_cohesive_execution_contract_is_discoverable() {
        let services = super::PaneRuntimePlugin::provided_services().unwrap();
        for version in [1, 2, 3] {
            assert!(services.iter().all(
                |service| service.interface_id != format!("pane-runtime-execution-v{version}")
            ));
        }
        assert!(
            services
                .iter()
                .any(|service| service.interface_id == "pane-runtime-execution-v4")
        );
    }
}

bmux_plugin_sdk::plugin!(PaneRuntimePlugin);

#[derive(Default)]
pub struct PaneRuntimePlugin {
    /// The host handles this instance's activation received.
    host: switchy_thread::sync::RwLock<runtime::PaneRuntimeHost>,
    /// The frontend activation's prompt and action ports (an attachment's
    /// kept instance, which runs `pane-padding-configure`).
    frontend: bmux_plugin::activation_ports::ActivationPorts,
    /// Whether this is a frontend instance: it binds the ports and runs no
    /// pane runtime of its own.
    is_frontend: switchy_thread::sync::atomic::AtomicBool,
}

fn slot_mut<T>(
    slot: &switchy_thread::sync::RwLock<T>,
) -> std::result::Result<
    switchy_thread::sync::RwLockWriteGuard<'_, T>,
    bmux_plugin_sdk::PluginCommandError,
> {
    slot.write()
        .map_err(|_| bmux_plugin_sdk::PluginCommandError::failed("plugin state lock poisoned"))
}

impl PaneRuntimePlugin {
    fn frontend_only(&self) -> bool {
        self.is_frontend
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
    }

    fn host(&self) -> runtime::PaneRuntimeHost {
        self.host
            .read()
            .map(|host| host.clone())
            .unwrap_or_default()
    }

    /// Services the generated manifest declares. The BPDL world provides the
    /// read-only spawn queries but not the unsupported spawn commands.
    #[cfg(test)]
    fn provided_services() -> bmux_plugin_sdk::Result<Vec<bmux_plugin_sdk::PluginService>> {
        plugin_definition()
            .declarations()
            .map(|declarations| declarations.services)
            .map_err(
                |error| bmux_plugin_sdk::PluginError::InvalidNativeServiceOutput {
                    plugin_id: declaration::PLUGIN_ID.into(),
                    details: error.to_string(),
                },
            )
    }
}

impl Plugin for PaneRuntimePlugin {
    /// A frontend instance (an attachment's kept instance) only binds the
    /// attachment's prompt and action ports; the server's backend owns the
    /// pane runtime.
    fn activate(
        &self,
        cx: &mut Activation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        let bound = if cx.lifecycle().scope.role == ComponentRole::Frontend {
            self.is_frontend
                .store(true, switchy_thread::sync::atomic::Ordering::Release);
            self.frontend.activate(cx.lifecycle())
        } else {
            Ok(())
        };
        std::future::ready(bound)
    }

    /// The host aborted this activation's tasks before this hook.
    fn deactivate(
        &self,
        cx: &mut Deactivation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        let released = if self.frontend_only() {
            self.frontend
                .close(cx.lifecycle())
                .and_then(|()| self.frontend.drained(cx.lifecycle()))
        } else {
            Ok(())
        };
        std::future::ready(released)
    }

    fn declare(d: &mut Declarations<Self>) {
        d.blocking_activate(Self::activate)
            .blocking_deactivate(Self::deactivate)
            .blocking_command("pane-padding-show", Self::run_command)
            .blocking_command("pane-padding-set", Self::run_command)
            .blocking_command("pane-padding-configure", Self::run_command)
            .blocking_command("pane-padding-reset", Self::run_command)
            .native_command(
                "claim-viewport",
                |plugin: &Self, _cx: &Call, context: NativeCommandContext| {
                    std::future::ready(
                        commands::claim_viewport(&plugin.host(), &context),
                    )
                },
            )
            // Attach commands await the typed services they call; they check
            // their caller with the invocation's own context, as `route` does.
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_runtime_commands::v1::AttachRuntimeCommands>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_viewport_owner_v1::v1::AttachViewportOwnerV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_state::v1::PaneRuntimeState>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_commands::v1::PaneRuntimeCommands>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::v1::PaneRuntimeExecutionV4>()
            .blocking_services(Self::invoke_service, None)
            .typed_services(|_, context, registry| {
                Self::register_typed_services(&context, registry);
                Ok(())
            })
            // The snapshot plugin saves and restores the pane runtime through
            // its participant point.
            .extend::<participant::Point>(participant::Data {
                participants: vec![
                    snapshot::PANE_RUNTIME_PLUGIN_SNAPSHOT_ID
                        .as_str()
                        .to_owned(),
                ],
            })
            // The host tells it of every connection and its end: a connection
            // that ends ends its attach stream.
            .extend::<connections::Point>(connections::Data {
                connected: true,
                disconnected: true,
                attachments: false,
            });
    }
}

impl PaneRuntimePlugin {
    /// Activate this instance's runtime (synchronous body).
    ///
    /// # Errors
    /// Returns the failure the synchronous body reports.
    pub fn activate(
        &self,
        context: &NativeLifecycleContext,
        tasks: Option<bmux_plugin_sdk::HostAsyncHandle>,
    ) -> std::result::Result<(), PluginCommandError> {
        if self.frontend_only() {
            return Ok(());
        }
        // The host handles this activation received; every runtime, handler
        // and task reaches the host through them.
        let states = bmux_plugin::activation_state_registry(context);
        let events = bmux_plugin::activation_event_bus(context);
        *slot_mut(&self.host)? = runtime::PaneRuntimeHost::new(states, events)
            .with_ports(&context.capabilities)
            .with_owners(context.host_service_port.clone());
        let host = &self.host();
        // Keep the session bindings synchronous code reads current.
        if let (Some(tasks), Some(bus), Some(owners)) = (tasks, host.events(), host.owners()) {
            owner_state::follow_session_contexts(
                &tasks,
                bus.clone(),
                owners.clone(),
                host.session_contexts(),
            )
            .map_err(PluginCommandError::failed)?;
        }
        // Tell the snapshot plugin when saved pane state changes.
        if let Some(services) = context.host_service_port.clone() {
            host.report_snapshot_changes(snapshot::changes_report(services));
        }
        runtime::activate_managed_scope(host);
        application_resurrection::activate(host, context);
        readiness::activate(host, context);
        let execution_settings =
            runtime::session_control::ExecutionSettings::parse(context.settings.as_ref())
                .map_err(PluginCommandError::invalid_arguments)?;
        runtime::session_control::activate(host, context, execution_settings);
        runtime::reservations::activate(host, context);
        // Register the focus-state channel so subscribers (e.g.
        // the decoration plugin) can observe the focused pane per
        // session. Seeded empty — `publish_focus_state_snapshot`
        // republishes the full map on every session-mutating pane
        // command (via `handlers::publish_focus_state_snapshot`).
        if let Some(events) = host.events() {
            events.register_state_channel::<SessionFocusStateMap>(
                pane_runtime_focus::STATE_KIND,
                SessionFocusStateMap {
                    entries: BTreeMap::new(),
                    revision: 0,
                },
            );
            events.register_channel::<PaneEvent>(pane_runtime_events::EVENT_KIND);
            events.register_channel::<
                bmux_pane_runtime_plugin_api::pane_runtime_terminal_events::TerminalEvent,
            >(bmux_pane_runtime_plugin_api::pane_runtime_terminal_events::EVENT_KIND);
        }
        // Publish the initial snapshot so any already-registered
        // subscribers see the current focus state immediately (even
        // though the map is usually empty at activate time — sessions
        // are created later).
        handlers::publish_focus_state_snapshot(host);

        let config = host
            .states()
            .get::<bmux_pane_runtime_plugin_api::PaneRuntimePluginConfig>()
            .and_then(|handle| handle.read().ok().map(|guard| (*guard).clone()))
            .unwrap_or_else(|| bmux_pane_runtime_plugin_api::PaneRuntimePluginConfig {
                shell: switchy_env::var("SHELL")
                    .ok()
                    .filter(|shell| !shell.trim().is_empty())
                    .unwrap_or_else(|| crate::platform::baseline_shell().to_string()),
                pane_term: "xterm-256color".to_string(),
                bracketed_paste: true,
                shell_integration_root: None,
            });
        let padding_config = padding::PanePaddingConfig::parse(context.settings.as_ref())
            .map_err(PluginCommandError::invalid_arguments)?;
        let viewport_settings =
            runtime::viewport_owner::ViewportSettings::parse(context.settings.as_ref())
                .map_err(PluginCommandError::invalid_arguments)?;
        runtime::activate_pane_runtime(host, config, padding_config, viewport_settings)
            .map_err(PluginCommandError::failed)?;
        Ok(())
    }

    fn deactivate(
        &self,
        _context: &NativeLifecycleContext,
    ) -> std::result::Result<(), PluginCommandError> {
        if self.frontend_only() {
            return Ok(());
        }
        let host = &self.host();
        if let Some(handle) = host
            .states()
            .get::<runtime::PanePaddingRuntimeHandle>()
            .and_then(|handle| handle.read().ok().map(|guard| guard.clone()))
        {
            handle
                .cancel_all_previews()
                .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        }
        Ok(())
    }

    fn run_command(
        &self,
        context: &NativeCommandContext,
    ) -> std::result::Result<i32, PluginCommandError> {
        commands::run(&self.host(), &self.frontend, context)?;
        Ok(bmux_plugin_sdk::EXIT_OK)
    }

    /// Serve one hand-routed service invocation (synchronous body).
    pub fn invoke_service(&self, context: &NativeServiceContext) -> ServiceResponse {
        handlers::route(&self.host(), context)
    }

    fn register_typed_services(
        _context: &TypedServiceRegistrationContext<'_>,
        _registry: &mut TypedServiceRegistry,
    ) {
    }
}

#[cfg(test)]
mod definition_contract_tests {
    #[test]
    fn permissions_policy_is_declared_but_not_required_for_local_admission() {
        let definition = super::plugin_definition();
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        assert!(
            manifest
                .optional_capabilities
                .iter()
                .any(|capability| capability.as_str() == "bmux.sessions.policy")
        );
        assert!(
            !manifest
                .required_capabilities
                .iter()
                .any(|capability| capability.as_str() == "bmux.sessions.policy")
        );
        assert!(
            !definition
                .metadata
                .required_capabilities
                .iter()
                .any(|capability| capability == "bmux.sessions.policy")
        );
    }

    #[test]
    fn explicit_contract_versions_preserve_service_wire_routes() {
        let definition = super::plugin_definition();
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        definition.validate().unwrap();
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        assert_eq!(definition.metadata.version, manifest.version);
        assert_eq!(definition.metadata.roles, manifest.component_roles);
        let declared: std::collections::BTreeSet<_> = manifest
            .contracts
            .iter()
            .map(|contract| (&contract.interface_id, contract.major, contract.minor))
            .collect();
        let embedded: std::collections::BTreeSet<_> = definition
            .metadata
            .contracts
            .iter()
            .map(|contract| (&contract.interface_id, contract.major, contract.minor))
            .collect();
        assert_eq!(embedded, declared);
        let mut services = definition.declarations().unwrap().services;
        services.extend(super::PaneRuntimePlugin::provided_services().unwrap());
        for service in services {
            let contract = definition
                .metadata
                .contracts
                .iter()
                .find(|contract| contract.interface_id == service.interface_id)
                .expect("every retained route requires explicit compatibility metadata");
            // A versioned route (`name/vN`) negotiates major N; the rest are v1.
            let major = service
                .interface_id
                .rsplit_once("/v")
                .map_or(1, |(_, version)| version.parse::<u16>().unwrap());
            assert_eq!(
                (contract.major, contract.minor),
                (major, 0),
                "{}",
                service.interface_id
            );
        }
    }
}
