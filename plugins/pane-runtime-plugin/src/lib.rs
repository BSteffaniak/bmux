//! bmux pane-runtime plugin.
//!
//! Owns the concrete pane runtime and exposes it through typed services.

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
        imports: {
            snapshot: {
                schema: ::bmux_snapshot_plugin_api::export_schema,
                crate_path: ::bmux_snapshot_plugin_api,
            },
            host: {
                schema: ::bmux_plugin_sdk::export_host_schema,
                crate_path: ::bmux_plugin_sdk::host_points,
            },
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
use bmux_plugin_sdk::host_points::extension_points::lifecycle_v1 as lifecycle;
use bmux_plugin_sdk::host_points::host_lifecycle_types::ShutdownPhase;
use bmux_plugin_sdk::prelude::*;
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
switchy_async::inject_yields_mod! { mod latency_trace; }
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
    /// The sessions that ran when a snapshot was last checked, for the restore
    /// that follows.
    ran_at_validate:
        switchy_thread::sync::Mutex<std::collections::BTreeSet<bmux_session_models::SessionId>>,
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

/// The host event that tells of a signal asking the server to stop.
const STOP_REQUESTED: &str = "bmux.core/server_stop_requested";

impl PaneRuntimePlugin {
    /// Host events: a signal that stops the server may have ended the panes'
    /// programs as well, which are saved as running all the same.
    #[switchy_async::inject_yields]
    async fn host_event(
        &self,
        event: bmux_plugin_sdk::PluginEvent,
    ) -> bmux_plugin_sdk::author::Result<()> {
        if event.kind.as_str() == STOP_REQUESTED
            && let Some(at) = event
                .payload
                .get("requested_at_epoch_ms")
                .and_then(serde_json::Value::as_u64)
        {
            self.host()
                .stop_requested(std::time::UNIX_EPOCH + std::time::Duration::from_millis(at))
                .await;
        }
        Ok(())
    }

    fn frontend_only(&self) -> bool {
        self.is_frontend
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
    }

    fn host(&self) -> runtime::PaneRuntimeHost {
        self.host.read().map_or_default(|host| host.clone())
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
            self.activate_runtime(&cx.native_with_capabilities(), cx.tasks().cloned())
                .map_err(|error| author::Error::failed(error.message))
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
            self.cancel_padding_previews()
                .map_err(|error| author::Error::failed(error.message))
        };
        std::future::ready(released)
    }

    fn declare(d: &mut Declarations<Self>) {
        d.native_command("pane-padding-show", Self::run_command)
            .native_command("pane-padding-set", Self::run_command)
            .native_command("pane-padding-configure", Self::run_command)
            .native_command("pane-padding-reset", Self::run_command)
            .native_command(
                "claim-viewport",
                |plugin: &Self, _cx: &Call, context: NativeCommandContext| {
                    std::future::ready(
                        commands::claim_viewport(&plugin.host(), &context),
                    )
                },
            )
            // Every provider checks its caller with the invocation's own
            // context (an observer only observes; the route must be admitted)
            // and runs under the invocation's input authority.
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_runtime_commands::v1::AttachRuntimeCommands>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_client_restrictions_v1::v1::AttachClientRestrictionsV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_client_images_v1::v1::AttachClientImagesV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_detach_clients_v1::v1::AttachDetachClientsV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_viewport_owner_v1::v1::AttachViewportOwnerV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_terminal_colors_v1::v1::AttachTerminalColorsV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_state::v1::PaneRuntimeState>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_commands::v1::PaneRuntimeCommands>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_floating_v1::v1::PaneRuntimeFloatingV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_floating_state_v1::v1::PaneRuntimeFloatingStateV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_layout_v1::v1::PaneRuntimeLayoutV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_moves_v1::v1::PaneRuntimeMovesV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_moves_state_v1::v1::PaneRuntimeMovesStateV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::v1::PaneRuntimeExecutionV4>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::v1::PaneRuntimeEnvironmentV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_pointer_grid_v3::v1::PaneRuntimePointerGridV3>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_live_presentation_v1::v1::PaneRuntimeLivePresentationV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::v1::PaneRuntimePresentationWaitV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::v1::PaneRuntimePresentationV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_capture_v1::v1::PaneRuntimeCaptureV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_output_filters_v1::v1::PaneRuntimeOutputFiltersV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_view_size_v1::v1::PaneRuntimeViewSizeV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_shared_input_v1::v1::PaneRuntimeSharedInputV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_partial_input_v1::v1::PaneRuntimePartialInputV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_human_input_v1::v1::PaneRuntimeHumanInputV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_spawn_v1::v1::PaneRuntimeSpawnV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::v1::PaneRuntimeReadinessV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::pane_runtime_recording_v1::v1::PaneRuntimeRecordingV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_runtime_state::v3::AttachRuntimeState>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_paced_frames_v1::v1::AttachPacedFramesV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_capture_slices_v1::v1::AttachCaptureSlicesV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_history_search_v1::v1::AttachHistorySearchV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_image_contents_v1::v1::AttachImageContentsV1>()
            .provide_with_service_context::<dyn bmux_pane_runtime_plugin_api::attach_captured_images_v1::v1::AttachCapturedImagesV1>()
            .on_event(Self::host_event)
            // The snapshot plugin saves and restores the pane runtime through
            // its participant point.
            .extend::<participant::Point>()
            // The host tells it of every connection and its end: a connection
            // that ends ends its attach stream.
            .extend::<connections::Point>()
            // The host releases every pane in its release shutdown phase.
            .extend::<lifecycle::Point>();
    }
}

// The behaviors are async by signature; startup has nothing to do.
#[allow(clippy::unused_async_trait_impl)]
#[switchy_async::inject_yields]
impl lifecycle::Behavior for PaneRuntimePlugin {
    async fn startup(&self, _cx: &Call) -> author::Result<()> {
        Ok(())
    }

    /// Release every pane in the release phase; a frontend instance runs
    /// none.
    async fn shutdown(&self, _cx: &Call, phase: ShutdownPhase) -> author::Result<()> {
        if phase != ShutdownPhase::Release || self.frontend_only() {
            return Ok(());
        }
        runtime::release_for_shutdown(&self.host())
            .await
            .map_err(author::Error::failed)
    }
}

/// The terminal the panes run, from the activation's `terminal` settings
/// (which a server host selects from its configuration): `shell`,
/// `pane_term`, `bracketed_paste`, `shell_integration_root`, `scrollback_rows`,
/// `images` and `colors` (those reported to programs that ask). Unset, the shell is `$SHELL` (else the platform's baseline
/// shell), the terminal `xterm-256color`, with bracketed paste, no shell
/// integration, 10 000 lines of scrollback and the default image limits.
fn terminal_settings(
    settings: Option<&bmux_toml::Value>,
) -> Result<bmux_pane_runtime_plugin_api::PaneRuntimePluginConfig, String> {
    let mut config = bmux_pane_runtime_plugin_api::PaneRuntimePluginConfig {
        shell: switchy_env::var("SHELL")
            .ok()
            .filter(|shell| !shell.trim().is_empty())
            .unwrap_or_else(|| crate::platform::baseline_shell().to_string()),
        pane_term: "xterm-256color".to_string(),
        bracketed_paste: true,
        shell_integration_root: None,
        scrollback_rows: bmux_terminal_grid::GridLimits::default().scrollback_rows,
        images: bmux_pane_runtime_plugin_api::PaneImageSettings::default(),
        colors: bmux_terminal_protocol::ReportedColors::default(),
    };
    let Some(table) = settings.and_then(|settings| settings.get("terminal")) else {
        return Ok(config);
    };
    let table = table
        .as_table()
        .ok_or("pane runtime `terminal` settings must be a table")?;
    let text = |key: &str, value: &bmux_toml::Value| {
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("pane runtime `terminal.{key}` must be a string"))
    };
    for (key, value) in table {
        match key.as_str() {
            "shell" => config.shell = text(key, value)?,
            "pane_term" => config.pane_term = text(key, value)?,
            "bracketed_paste" => {
                config.bracketed_paste = value
                    .as_bool()
                    .ok_or("pane runtime `terminal.bracketed_paste` must be a boolean")?;
            }
            "shell_integration_root" => {
                config.shell_integration_root = Some(text(key, value)?.into());
            }
            "scrollback_rows" => {
                config.scrollback_rows = value
                    .as_integer()
                    .and_then(|rows| usize::try_from(rows).ok())
                    .ok_or(
                        "pane runtime `terminal.scrollback_rows` must be a non-negative integer",
                    )?;
            }
            "images" => {
                config.images = bmux_toml::from_value(value.clone()).map_err(|error| {
                    format!("pane runtime `terminal.images` settings are invalid: {error}")
                })?;
            }
            "colors" => {
                config.colors = bmux_toml::from_value(value.clone()).map_err(|error| {
                    format!("pane runtime `terminal.colors` settings are invalid: {error}")
                })?;
            }
            other => return Err(format!("unknown pane runtime `terminal` setting `{other}`")),
        }
    }
    Ok(config)
}

#[switchy_async::inject_yields]
impl PaneRuntimePlugin {
    /// Activate this instance's runtime: its host handles, the channels it
    /// publishes and follows, and the runtime manager with its tasks.
    fn activate_runtime(
        &self,
        context: &NativeLifecycleContext,
        tasks: Option<bmux_plugin_sdk::HostAsyncHandle>,
    ) -> std::result::Result<(), PluginCommandError> {
        // The host handles this activation received; every runtime, handler
        // and task reaches the host through them.
        let events = bmux_plugin::activation_event_bus(context);
        *slot_mut(&self.host)? = runtime::PaneRuntimeHost::new(events)
            .with_ports(&context.capabilities)
            .with_owners(context.host_service_port.clone());
        let host = &self.host();
        // Keep the session bindings synchronous code reads, and the cleared
        // selections each keystroke checks, current.
        if let (Some(tasks), Some(bus)) = (&tasks, host.events()) {
            owner_state::follow_cleared_selections(tasks, bus.clone(), host.cleared_selections())
                .map_err(PluginCommandError::failed)?;
            owner_state::follow_client_selection_events(tasks, bus.clone(), host.clone())
                .map_err(PluginCommandError::failed)?;
            if let Some(owners) = host.owners() {
                owner_state::follow_session_contexts(
                    tasks,
                    bus.clone(),
                    owners.clone(),
                    host.session_contexts(),
                )
                .map_err(PluginCommandError::failed)?;
            }
        }
        // Tell the snapshot plugin when saved pane state changes.
        if let Some(services) = context.host_service_port.clone() {
            host.report_snapshot_changes(
                snapshot::changes_report(services.clone()),
                snapshot::removals_report(services),
            );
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

        let config = terminal_settings(context.settings.as_ref())
            .map_err(PluginCommandError::invalid_arguments)?;
        let padding_config = padding::PanePaddingConfig::parse(context.settings.as_ref())
            .map_err(PluginCommandError::invalid_arguments)?;
        let viewport_settings =
            runtime::viewport_owner::ViewportSettings::parse(context.settings.as_ref())
                .map_err(PluginCommandError::invalid_arguments)?;
        runtime::activate_pane_runtime(host, config, padding_config, viewport_settings)
            .map_err(PluginCommandError::failed)?;
        // It tells the runtime, so it starts once there is one.
        if let (Some(tasks), Some(bus)) = (tasks, host.events()) {
            owner_state::follow_client_focus(&tasks, bus.clone(), host.clone())
                .map_err(PluginCommandError::failed)?;
        }
        Ok(())
    }

    /// End every padding preview this instance's runtime holds.
    fn cancel_padding_previews(&self) -> std::result::Result<(), PluginCommandError> {
        let host = &self.host();
        if let Some(handle) = host.pane_padding_handle() {
            handle
                .cancel_all_previews()
                .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        }
        Ok(())
    }

    async fn run_command(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        commands::run(&self.host(), &self.frontend, cx, context).await?;
        Ok(bmux_plugin_sdk::EXIT_OK)
    }
}

#[cfg(test)]
mod terminal_settings_tests {
    #[test]
    fn a_host_selected_terminal_reaches_the_runtime_beside_the_other_settings() {
        let settings: bmux_toml::Value = bmux_toml::from_str(
            "[terminal]\nshell = \"/bin/zsh\"\npane_term = \"bmux-256color\"\n\
             bracketed_paste = false\nshell_integration_root = \"/state/si\"\n\
             [execution]\nsweep_on_exit = true\n",
        )
        .unwrap();
        let config = super::terminal_settings(Some(&settings)).unwrap();
        assert_eq!(config.shell, "/bin/zsh");
        assert_eq!(config.pane_term, "bmux-256color");
        assert!(!config.bracketed_paste);
        assert_eq!(
            config.shell_integration_root,
            Some(std::path::PathBuf::from("/state/si"))
        );
        // The strict padding parse accepts the terminal table.
        assert!(crate::padding::PanePaddingConfig::parse(Some(&settings)).is_ok());
        let unset = super::terminal_settings(None).unwrap();
        assert_eq!(unset.pane_term, "xterm-256color");
        assert!(unset.bracketed_paste);
        assert_eq!(unset.scrollback_rows, 10_000);
        let limits: bmux_toml::Value = bmux_toml::from_str(
            "[terminal]\nscrollback_rows = 250\n\
             [terminal.images]\nmax_image_bytes = 7\nmax_total_image_bytes = 9\n",
        )
        .unwrap();
        let limited = super::terminal_settings(Some(&limits)).unwrap();
        assert_eq!(limited.scrollback_rows, 250);
        assert_eq!(limited.images.max_image_bytes, 7);
        assert_eq!(limited.images.max_total_image_bytes, 9);
        assert_eq!(
            limited.images.max_images_per_pane,
            bmux_pane_runtime_plugin_api::PaneImageSettings::default().max_images_per_pane,
            "an unset image limit keeps its default"
        );
        let unknown: bmux_toml::Value = bmux_toml::from_str("[terminal]\nwidth = 3\n").unwrap();
        assert!(super::terminal_settings(Some(&unknown)).is_err());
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

#[cfg(test)]
mod participant_contribution_tests {
    use super::participant;

    /// The package's BPDL `contribute snapshot.participant@1` names the
    /// participants this plugin serves, so the snapshot plugin routes their
    /// payloads back to it.
    #[test]
    fn the_bpdl_contribution_names_the_served_participants() {
        let data = bmux_plugin_sdk::author::manifest_contribution::<participant::Point>(
            crate::declaration::PLUGIN_MANIFEST,
        )
        .expect("participant contribution");
        assert_eq!(
            data.participants,
            [crate::snapshot::PANE_RUNTIME_PLUGIN_SNAPSHOT_ID.as_str()]
        );
    }
}
