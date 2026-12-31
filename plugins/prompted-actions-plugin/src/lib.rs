#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Prompted Actions plugin for bmux.
//!
//! Provides config-driven prompted actions — keybinding-triggered flows that
//! collect values with one form, substitute them into an action template, and
//! dispatch the result to the attach loop.
//!
//! # Configuration
//!
//! Actions are defined in the user's bmux config:
//!
//! ```toml
//! [plugins.settings."bmux.prompted_actions"]
//!
//! [[plugins.settings."bmux.prompted_actions".actions]]
//! name = "recording-cut"
//! title = "Cut Recording"
//! submit_label = "Export"
//! command = "plugin:bmux.recording:recording-cut --last-seconds {seconds} --export-fps {fps}"
//!
//! [[plugins.settings."bmux.prompted_actions".actions.prompts]]
//! key = "seconds"
//! type = "text"
//! title = "Seconds"
//! placeholder = "last N seconds"
//! validation = "positive_integer"
//!
//! [[plugins.settings."bmux.prompted_actions".actions.prompts]]
//! key = "fps"
//! type = "text"
//! title = "Frame rate"
//! default = "24"
//! validation = "positive_integer"
//! ```
//!
//! Keybinding:
//!
//! ```toml
//! [keybindings.global]
//! "ctrl+alt+r" = "plugin:bmux.prompted_actions:run recording-cut"
//! ```

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/prompted-actions-plugin.bpdl",
        manifest: true,
    }
}

mod config;
mod sequence;

use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::rt;

/// At most this many prompt flows of one frontend run at once.
const MAX_ACTIVE_FLOWS: usize = 16;

#[derive(Default)]
pub struct PromptedActionsPlugin {
    binding: bmux_plugin::activation_ports::ActivationPorts,
    tasks: switchy_thread::sync::Mutex<Vec<rt::JoinHandle<()>>>,
}

impl Drop for PromptedActionsPlugin {
    fn drop(&mut self) {
        // Aborts only this frontend's prompt flows, never the backend work
        // that a successfully submitted action may have started.
        if let Ok(tasks) = self.tasks.get_mut() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
    }
}

impl PromptedActionsPlugin {
    /// Supply ports for one subsequent scoped activation; no channels are live
    /// until `PluginInstance::activate` binds that activation.
    #[must_use]
    pub fn with_ports(
        prompt: bmux_plugin::prompt::PromptPort,
        actions: bmux_plugin::action_dispatch::ActionDispatchPort,
    ) -> Self {
        Self {
            binding: bmux_plugin::activation_ports::ActivationPorts::fixed(prompt, actions),
            tasks: switchy_thread::sync::Mutex::default(),
        }
    }

    /// Start one prompt flow on plug-rt; the command returns once it is
    /// submitted, and the flow dispatches its action when the form is.
    fn start_flow(&self, context: &NativeCommandContext) -> Result<i32, PluginCommandError> {
        let (prompt, actions) = self.binding.ports()?;
        let action = resolve_prompted_action(context)?;
        if !rt::runtime_available() {
            return Err(PluginCommandError::unavailable(
                "prompted actions require a frontend async runtime",
            ));
        }
        let mut tasks = self.tasks.lock().map_err(|_| {
            PluginCommandError::unavailable("prompted action task owner requires recovery")
        })?;
        tasks.retain(|task| !task.is_finished());
        if tasks.len() >= MAX_ACTIVE_FLOWS {
            return Err(PluginCommandError::unavailable(
                "too many active prompted action flows",
            ));
        }
        tasks.push(rt::spawn_named(
            "prompted-action",
            sequence::run_prompted_sequence(action, prompt, actions),
        ));
        drop(tasks);
        Ok(EXIT_OK)
    }
}

fn resolve_prompted_action(
    context: &NativeCommandContext,
) -> Result<config::ActionDef, PluginCommandError> {
    let action_name = context
        .arguments
        .first()
        .ok_or_else(|| PluginCommandError::invalid_arguments("missing action name argument"))?;

    let plugin_config =
        config::parse_config(context.settings.as_ref()).map_err(PluginCommandError::failed)?;

    let action_def = plugin_config
        .actions
        .into_iter()
        .find(|a| a.name == *action_name)
        .ok_or_else(|| {
            PluginCommandError::failed(format!(
                "unknown prompted action: {action_name:?} (available: {})",
                plugin_config_action_names_display(context.settings.as_ref())
            ))
        })?;

    Ok(action_def)
}

/// Helper to produce a human-readable list of available action names for
/// error messages.
fn plugin_config_action_names_display(settings: Option<&bmux_toml::Value>) -> String {
    let Ok(config) = config::parse_config(settings) else {
        return "(config parse error)".into();
    };
    if config.actions.is_empty() {
        return "(none configured)".into();
    }
    config
        .actions
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

// Starting a flow only submits it to plug-rt; the command never suspends.
impl declaration::Commands for PromptedActionsPlugin {
    fn run(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> impl std::future::Future<Output = author::Result<i32>> + Send {
        std::future::ready(self.command_now(cx, &context))
    }
}

impl Plugin for PromptedActionsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.commands::<dyn declaration::Commands>();
    }

    fn activate(
        &self,
        cx: &mut Activation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        std::future::ready(self.binding.activate(cx.lifecycle()))
    }

    async fn deactivate(&self, cx: &mut Deactivation) -> author::Result<()> {
        self.binding.close(cx.lifecycle())?;
        let tasks = {
            let mut owned = self.tasks.lock().map_err(|_| {
                PluginCommandError::unavailable("prompted action task owner requires recovery")
            })?;
            std::mem::take(&mut *owned)
        };
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        self.binding.drained(cx.lifecycle())
    }
}

impl PromptedActionsPlugin {
    fn command_now(&self, cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
        if cx
            .cancellation()
            .is_some_and(bmux_plugin_sdk::ServiceCancellation::is_cancelled)
        {
            return Err(PluginCommandError::unavailable(
                "prompted action invocation cancelled",
            ));
        }
        self.start_flow(context)
    }
}

/// Define a frontend whose channels bind at activation time.
///
/// The trusted host must create both ports from the activation belonging to
/// this lifecycle context, retain its inboxes, and never select global channels.
/// # Panics
/// Panics if the embedded plugin declaration is rejected.
#[must_use]
pub fn plugin_definition_with_activation_ports(
    bind: impl Fn(
        &bmux_plugin_sdk::definition::PluginLifecycleContext,
    ) -> Result<
        (
            bmux_plugin::prompt::PromptPort,
            bmux_plugin::action_dispatch::ActionDispatchPort,
        ),
        PluginCommandError,
    > + Send
    + Sync
    + 'static,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    let bind: bmux_plugin::activation_ports::Binder = std::sync::Arc::new(bind);
    bmux_plugin_sdk::author::definition::<PromptedActionsPlugin>(
        crate::declaration::PLUGIN_MANIFEST,
        crate::declaration::SERVICE_CONTRACTS,
        move |scope| {
            Ok(PromptedActionsPlugin {
                binding: bmux_plugin::activation_ports::ActivationPorts::deferred(
                    scope.clone(),
                    bind.clone(),
                ),
                tasks: switchy_thread::sync::Mutex::default(),
            })
        },
    )
    .expect("embedded plugin declaration must be valid")
}

/// Retain compatibility with the create-context injector signature.
///
/// Callers must supply the exact activation's channels. The injector now runs
/// at activation, never at creation.
#[must_use]
pub fn plugin_definition_with_ports(
    inject: impl Fn(
        bmux_plugin_sdk::definition::PluginCreateContext,
    ) -> Result<
        (
            bmux_plugin::prompt::PromptPort,
            bmux_plugin::action_dispatch::ActionDispatchPort,
        ),
        PluginCommandError,
    > + Send
    + Sync
    + 'static,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    plugin_definition_with_activation_ports(move |context| inject(context.scope.clone()))
}

bmux_plugin_sdk::plugin!(
    PromptedActionsPlugin,
    create = |scope| Ok(PromptedActionsPlugin {
        binding: bmux_plugin::activation_ports::ActivationPorts::from_activation(scope.clone()),
        tasks: switchy_thread::sync::Mutex::default(),
    })
);

#[cfg(test)]
mod definition_tests {
    #[switchy_async::test]
    async fn author_factory_does_not_bind_until_activation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let definition = super::plugin_definition_with_activation_ports(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            Err(bmux_plugin_sdk::PluginCommandError::unavailable(
                "selected test host has no frontend",
            ))
        });
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::default(),
        );
        let owner = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        let scope = bmux_plugin_sdk::definition::PluginCreateContext {
            cli_command: None,
            runtime_scope: owner.runtime_id(),
            instance: owner.instance_id(),
            role: bmux_plugin_sdk::definition::ComponentRole::Frontend,
        };
        let plugin = definition.create(scope.clone()).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let lifecycle = bmux_plugin::activation_ports::lifecycle_context(scope, owner.id());
        assert!(plugin.activate(lifecycle).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn definition_preserves_manifest_and_frontend_role() {
        let definition = super::plugin_definition();
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        let embedded = bmux_plugin::PluginManifest::from_toml_str(
            definition.metadata.manifest_toml.as_deref().unwrap(),
        )
        .unwrap();
        assert_eq!(
            (embedded.id, embedded.version, embedded.component_roles),
            (
                manifest.id.clone(),
                manifest.version,
                manifest.component_roles
            )
        );
        assert_eq!(
            definition.metadata.roles,
            vec![bmux_plugin_sdk::definition::ComponentRole::Frontend]
        );
    }

    #[switchy_async::test]
    async fn dropping_one_frontend_aborts_only_its_prompt_flow() {
        let first = super::PromptedActionsPlugin::default();
        let second = super::PromptedActionsPlugin::default();
        // Each flow holds a sender; its receiver closes when the flow ends.
        let flow = |plugin: &super::PromptedActionsPlugin| {
            let (alive, ended) = switchy_async::sync::oneshot::channel::<()>();
            plugin
                .tasks
                .lock()
                .unwrap()
                .push(super::rt::spawn(async move {
                    let _alive = alive;
                    std::future::pending::<()>().await;
                }));
            ended
        };
        let first_ended = flow(&first);
        let mut second_ended = flow(&second);
        drop(first);
        super::rt::time::timeout(bmux_test_support::wait::HANG_GUARD, first_ended)
            .await
            .expect("the dropped frontend's flow ends")
            .expect_err("the flow was aborted, not completed");
        assert!(matches!(
            second_ended.try_recv(),
            Err(switchy_async::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(second);
    }

    fn command_context(settings: bmux_toml::Value) -> bmux_plugin_sdk::NativeCommandContext {
        bmux_plugin_sdk::NativeCommandContext {
            plugin_id: "bmux.prompted_actions".into(),
            command: "run".into(),
            arguments: vec!["cut".into()],
            required_capabilities: Vec::new(),
            provided_capabilities: Vec::new(),
            services: Vec::new(),
            available_capabilities: Vec::new(),
            enabled_plugins: Vec::new(),
            plugin_search_roots: Vec::new(),
            registered_plugins: Vec::new(),
            active_keybindings: Vec::new(),
            host: bmux_plugin_sdk::HostMetadata {
                product_name: "test".into(),
                product_version: "test".into(),
                plugin_api_version: bmux_plugin_sdk::ApiVersion::new(1, 1),
                plugin_abi_version: bmux_plugin_sdk::ApiVersion::new(1, 1),
            },
            connection: bmux_plugin_sdk::HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: Vec::new(),
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings: Some(settings),
            plugin_settings_map: std::collections::BTreeMap::new(),
            caller_client_id: None,
            invocation_source: bmux_plugin_sdk::NativeCommandInvocationSource::Unknown,
            host_kernel_bridge: None,
            host_service_port: None,
        }
    }

    /// The generated `run` handler submits the action's form on the
    /// activation's prompt port and dispatches the filled template once the
    /// form is submitted.
    #[switchy_async::test]
    #[allow(clippy::literal_string_with_formatting_args)] // `{seconds}` is a template placeholder.
    async fn run_command_prompts_then_dispatches_the_filled_action() {
        use super::declaration::Commands as _;
        use bmux_plugin_sdk::{PromptFormValue, PromptResponse, PromptValue};

        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::default(),
        );
        let owner = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        owner.mark_active().unwrap();
        let (prompt, mut prompts) =
            bmux_plugin::prompt::PromptPort::channel(owner.clone(), 2).unwrap();
        let (actions, mut dispatched) =
            bmux_plugin::action_dispatch::ActionDispatchPort::channel(owner.clone(), 2).unwrap();
        let plugin = super::PromptedActionsPlugin::with_ports(prompt, actions);
        let scope = bmux_plugin_sdk::definition::PluginCreateContext {
            cli_command: None,
            runtime_scope: owner.runtime_id(),
            instance: owner.instance_id(),
            role: bmux_plugin_sdk::definition::ComponentRole::Frontend,
        };
        let lifecycle = bmux_plugin::activation_ports::lifecycle_context(scope, owner.id());
        plugin.binding.activate(&lifecycle).unwrap();

        let settings: bmux_toml::Value = bmux_toml::from_str(
            r#"[[actions]]
name = "cut"
command = "plugin:bmux.recording:recording-cut --last-seconds {seconds}"

[[actions.prompts]]
key = "seconds"
type = "text"
title = "Seconds"
"#,
        )
        .unwrap();
        let cx = bmux_plugin_sdk::author::Call::default();
        assert_eq!(plugin.run(&cx, command_context(settings)).await.unwrap(), 0);

        let form = prompts.recv().await.unwrap();
        form.respond(PromptResponse::Submitted(PromptValue::Form(
            std::collections::BTreeMap::from([(
                "seconds".to_owned(),
                PromptFormValue::Text("30".into()),
            )]),
        )))
        .unwrap();
        assert_eq!(
            dispatched.recv().await.unwrap().action,
            "plugin:bmux.recording:recording-cut --last-seconds 30"
        );
    }

    #[switchy_async::test]
    async fn run_without_an_activation_has_no_ports() {
        use super::declaration::Commands as _;
        let plugin = super::PromptedActionsPlugin::default();
        let cx = bmux_plugin_sdk::author::Call::default();
        // Without an activation there are no ports to prompt on.
        let error = plugin
            .run(
                &cx,
                command_context(bmux_toml::Value::Table(bmux_toml::Table::new())),
            )
            .await
            .unwrap_err();
        assert!(error.message.contains("not active"), "{}", error.message);
    }
}

// Dynamic symbols belong to the X1 packaging target, not this implementation.

#[cfg(test)]
mod embedded_declaration_identity_tests {
    #[test]
    fn definition_and_selected_manifest_have_one_identity() {
        let definition = super::plugin_definition();
        definition.validate().expect("definition validates");
        let embedded = definition
            .metadata
            .manifest_toml
            .as_deref()
            .expect("embedded declaration");
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(embedded).expect("valid manifest");
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        assert_eq!(definition.metadata.version, manifest.version);
        assert_eq!(definition.metadata.roles, manifest.component_roles);
        assert_eq!(definition.metadata.contracts, manifest.contracts);
        assert_eq!(
            definition.metadata.required_capabilities,
            manifest
                .required_capabilities
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );

        // Deterministic verifier fixtures, not claims about built executable bytes.
        // Real selected artifact hashing remains the loader's responsibility.
        let expected_digest = "a".repeat(64);
        let wrong_digest = "b".repeat(64);
        let pinned = format!("artifact_sha256 = \"{expected_digest}\"\n{embedded}");
        let mut inventory = bmux_plugin::PluginCandidateInventory::new();
        inventory
            .add_bundled_manifest(&pinned)
            .expect("inventory declaration");
        for role in &manifest.component_roles {
            let selected = inventory
                .select(&bmux_plugin::PluginSelectionRequest {
                    plugin_id: manifest.id.clone(),
                    role: *role,
                    preference: bmux_plugin::PluginCandidatePreference::Bundled,
                    plugin_api: bmux_plugin_sdk::ApiVersion::new(1, 1),
                    native_abi: bmux_plugin_sdk::ApiVersion::new(1, 1),
                    contracts: manifest.contracts.clone(),
                })
                .expect("select declared role and contracts");
            selected
                .validate_embedded_metadata(&definition.metadata, &expected_digest)
                .expect("selected declaration and embedded identity match");
            assert!(
                selected
                    .validate_embedded_metadata(&definition.metadata, &wrong_digest)
                    .is_err()
            );
            let mut conflicting = definition.metadata.clone();
            conflicting.version.push_str("-conflict");
            assert!(
                selected
                    .validate_embedded_metadata(&conflicting, &expected_digest)
                    .is_err()
            );
        }
    }
}
