//! Activation-bound frontend ports: one facility for bundled and dynamic plugins.
//!
//! A host that runs frontends (an attachment) mints a [`PromptPort`] and an
//! [`ActionDispatchPort`] from each activation it owns, through its trusted
//! activation binder. Those ports are the only way plugin code opens prompts
//! or dispatches runtime actions; there is no process-global host.
//!
//! - **In process** the binder's ports are offered to the activation as
//!   activation capabilities and taken from them.
//! - **Dynamic** (a plug-rt library) live channels cannot cross the native
//!   ABI. The loader instead serves the same ports as plug-rt activation
//!   services of the instance's scope ([`serve_dynamic`]); the plugin's
//!   copy of this crate builds remote ports naming that scope
//!   ([`PromptPort::remote`], [`ActionDispatchPort::remote`]), and its calls
//!   reach the host's real prompt host and action dispatcher.
//!
//! Plugin code takes its ports with [`take`] (or keeps them with an
//! [`ActivationPorts`] binding) and never needs to know which packaging it
//! runs in.
use switchy_thread::sync::{Arc, Mutex};

use crate::{action_dispatch::ActionDispatchPort, prompt::PromptPort};
use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};
use bmux_plugin_sdk::PluginCommandError;
use bmux_plugin_sdk::definition::{
    ActivationCapabilities, ActivationId, PluginCreateContext, PluginLifecycleContext,
};

/// The prompt and action ports of one activation.
pub type Ports = (PromptPort, ActionDispatchPort);
/// Mints one activation's ports from its lifecycle context.
pub type Binder =
    Arc<dyn Fn(&PluginLifecycleContext) -> Result<Ports, PluginCommandError> + Send + Sync>;

fn unavailable(message: &str) -> PluginCommandError {
    PluginCommandError::unavailable(message)
}

/// Take the ports the host supplied to the activation of `context`.
///
/// In process they are activation capabilities. Inside a dynamic plugin they
/// are the plug-rt activation services the host bound to the scope entered
/// for this activation.
///
/// # Errors
/// The host supplied no ports for this activation (it is not a frontend
/// host, or they were already taken). There is no global fallback.
pub fn take(context: &PluginLifecycleContext) -> Result<Ports, PluginCommandError> {
    take_from(&context.capabilities)
}

/// [`take`] from an activation's capabilities directly.
///
/// # Errors
/// As [`take`].
pub fn take_from(capabilities: &ActivationCapabilities) -> Result<Ports, PluginCommandError> {
    let scope = bmux_plugin_runtime::rt::current_instance();
    let missing = || unavailable("activation-bound frontend ports not supplied");
    let prompt = capabilities
        .take::<PromptPort>()
        .ok()
        .or_else(|| PromptPort::remote(scope))
        .ok_or_else(missing)?;
    let actions = capabilities
        .take::<ActionDispatchPort>()
        .ok()
        .or_else(|| ActionDispatchPort::remote(scope))
        .ok_or_else(missing)?;
    Ok((prompt, actions))
}

/// Serve the ports a host binder offered a dynamic instance's activation as
/// plug-rt activation services of the instance's scope `handle`, taking them
/// out of `capabilities`. Other offered values stay behind: they are
/// in-process values a dynamic instance cannot receive.
pub(crate) fn serve_dynamic(
    plug_rt: &bmux_plugin_runtime::rt::host::PlugRtHost,
    handle: u64,
    capabilities: &ActivationCapabilities,
) {
    let services = HostPorts {
        prompt: capabilities.take::<PromptPort>().ok(),
        actions: capabilities.take::<ActionDispatchPort>().ok(),
    };
    if services.prompt.is_some() || services.actions.is_some() {
        plug_rt.bind_scope_services(handle, "bmux.frontend-ports", Arc::new(services));
    }
}

/// One dynamic activation's ports, as the host serves them over plug-rt.
struct HostPorts {
    prompt: Option<PromptPort>,
    actions: Option<ActionDispatchPort>,
}

impl ScopeServices for HostPorts {
    fn provides(&self, name: &str) -> bool {
        match name {
            crate::prompt::PROMPT_SERVICE => self.prompt.is_some(),
            crate::action_dispatch::ACTION_DISPATCH_SERVICE => self.actions.is_some(),
            _ => false,
        }
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        match name {
            crate::prompt::PROMPT_SERVICE => self
                .prompt
                .as_ref()
                .map(|port| crate::prompt::serve_remote(port, &request, events)),
            crate::action_dispatch::ACTION_DISPATCH_SERVICE => self
                .actions
                .as_ref()
                .map(|port| crate::action_dispatch::serve_remote(port, &request)),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Key {
    scope: PluginCreateContext,
    activation: ActivationId,
}

impl From<&PluginLifecycleContext> for Key {
    fn from(context: &PluginLifecycleContext) -> Self {
        Self {
            scope: context.scope.clone(),
            activation: context.activation,
        }
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Inactive,
    Binding(Key),
    Active(Key, Ports),
    Closing(Key),
    Closed(Key),
}

/// A frontend instance's binding of its ports to exactly one activation at a
/// time: bound when that activation starts, released when it closes, and
/// never reused by a later activation.
///
/// The default binding takes the host-supplied ports ([`take`]) of whichever
/// activation it is handed. Only a host that runs frontends supplies them, to
/// the instances it keeps: a frontend component, or the one component a
/// dual-role plugin packaged as a dynamic library exports. A plugin can
/// therefore tell its host-kept instance by a successful [`Self::activate`].
pub struct ActivationPorts {
    expected: Option<PluginCreateContext>,
    binder: Binder,
    phase: Mutex<Phase>,
}

impl Default for ActivationPorts {
    fn default() -> Self {
        Self {
            expected: None,
            binder: Arc::new(take),
            phase: Mutex::default(),
        }
    }
}

impl ActivationPorts {
    /// Bind the ports the host supplies to this exact activation ([`take`]).
    /// A host that supplies none fails activation explicitly.
    #[must_use]
    pub fn from_activation(scope: PluginCreateContext) -> Self {
        Self::deferred(scope, Arc::new(take))
    }

    /// Bind ports minted by `binder` when the instance created for `scope`
    /// activates.
    #[must_use]
    pub fn deferred(scope: PluginCreateContext, binder: Binder) -> Self {
        Self {
            expected: Some(scope),
            binder,
            phase: Mutex::default(),
        }
    }

    /// Bind exactly these ports to the next activation; they cannot be
    /// reused for another.
    #[must_use]
    pub fn fixed(prompt: PromptPort, actions: ActionDispatchPort) -> Self {
        let ports = Mutex::new(Some((prompt, actions)));
        Self {
            expected: None,
            binder: Arc::new(move |_| {
                ports
                    .lock()
                    .map_err(|_| unavailable("frontend binding requires recovery"))?
                    .take()
                    .ok_or_else(|| {
                        unavailable("fixed frontend ports cannot be reused for another activation")
                    })
            }),
            phase: Mutex::default(),
        }
    }

    /// Bind this activation's ports. Idempotent for the same activation.
    ///
    /// # Errors
    /// The context is not the activation of the instance created for this
    /// binding, another activation is bound, this one is retired, or the binder fails.
    pub fn activate(&self, context: &PluginLifecycleContext) -> Result<(), PluginCommandError> {
        if self
            .expected
            .as_ref()
            .is_some_and(|scope| scope != &context.scope)
        {
            return Err(unavailable(
                "frontend activation does not match created instance",
            ));
        }
        let key = Key::from(context);
        {
            let mut phase = self
                .phase
                .lock()
                .map_err(|_| unavailable("frontend binding requires recovery"))?;
            match &*phase {
                Phase::Active(current, _) if current == &key => return Ok(()),
                Phase::Binding(_) | Phase::Active(_, _) | Phase::Closing(_) => {
                    return Err(unavailable("frontend activation already admitted"));
                }
                Phase::Closed(current) if current == &key => {
                    return Err(unavailable("frontend activation is retired"));
                }
                Phase::Inactive | Phase::Closed(_) => {}
            }
            *phase = Phase::Binding(key.clone());
        }
        // The host may reenter or fail. Never call it under the binding lock.
        let result = (self.binder)(context);
        let mut phase = self
            .phase
            .lock()
            .map_err(|_| unavailable("frontend binding requires recovery"))?;
        if !matches!(&*phase, Phase::Binding(current) if current == &key) {
            return Err(unavailable("frontend activation closed while binding"));
        }
        let result = match result {
            Ok(ports) => {
                *phase = Phase::Active(key, ports);
                Ok(())
            }
            Err(error) => {
                *phase = Phase::Closed(key);
                Err(error)
            }
        };
        drop(phase);
        result
    }

    /// The active activation's ports.
    ///
    /// # Errors
    /// No activation is bound.
    pub fn ports(&self) -> Result<Ports, PluginCommandError> {
        let phase = self
            .phase
            .lock()
            .map_err(|_| unavailable("frontend binding requires recovery"))?;
        let result = match &*phase {
            Phase::Active(_, ports) => Ok(ports.clone()),
            _ => Err(unavailable("frontend activation ports are not active")),
        };
        drop(phase);
        result
    }

    /// Release the ports of the closing activation. The host closes
    /// admissions before this hook, then the plugin drains its tasks; a stale
    /// teardown must not revoke a later activation's channels.
    ///
    /// # Errors
    /// The context is not the bound activation.
    pub fn close(&self, context: &PluginLifecycleContext) -> Result<(), PluginCommandError> {
        if self
            .expected
            .as_ref()
            .is_some_and(|scope| scope != &context.scope)
        {
            return Err(unavailable(
                "frontend teardown does not match created instance",
            ));
        }
        let key = Key::from(context);
        let mut phase = self
            .phase
            .lock()
            .map_err(|_| unavailable("frontend binding requires recovery"))?;
        match &*phase {
            Phase::Binding(current)
            | Phase::Active(current, _)
            | Phase::Closing(current)
            | Phase::Closed(current)
                if current != &key =>
            {
                return Err(unavailable("frontend teardown does not match activation"));
            }
            _ => {}
        }
        *phase = Phase::Closing(key);
        drop(phase);
        Ok(())
    }

    /// Retire the closing activation once the plugin drained its tasks.
    ///
    /// # Errors
    /// The context is not the closing activation.
    pub fn drained(&self, context: &PluginLifecycleContext) -> Result<(), PluginCommandError> {
        let key = Key::from(context);
        let mut phase = self
            .phase
            .lock()
            .map_err(|_| unavailable("frontend binding requires recovery"))?;
        if !matches!(&*phase, Phase::Closing(current) if current == &key) {
            return Err(unavailable(
                "frontend drain does not match closing activation",
            ));
        }
        *phase = Phase::Closed(key);
        drop(phase);
        Ok(())
    }
}

/// A lifecycle context for activation `activation` of the instance created
/// for `scope`, with no host services: what a host or test that drives one
/// frontend instance directly hands its lifecycle hooks.
#[doc(hidden)]
#[must_use]
pub fn lifecycle_context(
    scope: PluginCreateContext,
    activation: ActivationId,
) -> PluginLifecycleContext {
    use bmux_plugin_sdk::{ApiVersion, HostConnectionInfo, HostMetadata, NativeLifecycleContext};
    PluginLifecycleContext {
        callback_execution: None,
        capabilities: ActivationCapabilities::default(),
        scope,
        activation,
        native: NativeLifecycleContext {
            plugin_id: "test.frontend".into(),
            required_capabilities: Vec::new(),
            provided_capabilities: Vec::new(),
            services: Vec::new(),
            available_capabilities: Vec::new(),
            enabled_plugins: Vec::new(),
            plugin_search_roots: Vec::new(),
            registered_plugins: Vec::new(),
            host: HostMetadata {
                product_name: "test".into(),
                product_version: "test".into(),
                plugin_api_version: ApiVersion::new(1, 1),
                plugin_abi_version: ApiVersion::new(1, 1),
            },
            connection: HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: Vec::new(),
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings: None,
            plugin_settings_map: std::collections::BTreeMap::new(),
            host_kernel_bridge: None,
            host_service_port: None,
            capabilities: ActivationCapabilities::default(),
        },
    }
}

#[cfg(test)]
#[path = "activation_ports_tests.rs"]
mod tests;
