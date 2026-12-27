//! What a process plugin's calls to its host run as (`process_protocol = 2`).
//!
//! A call goes through the same [`KernelServices`] as one of a scoped plugin:
//! it needs a capability the plugin's manifest declares, and it is made as the
//! invocation it serves, so what the calling client may not do, the plugin may
//! not do for it. No code of the plugin runs in this process, so nothing
//! outlives a call but the call itself.
use super::selected::{KernelServices, failure};
use bmux_plugin::ProcessHost;
use bmux_plugin_runtime::{ActivationScope, InstanceScope, InvocationScope};
use bmux_plugin_sdk::definition::PluginFuture;
use bmux_plugin_sdk::{
    BoundHostServicePort, HostServiceDispatch, HostServiceOwnedRequest, HostServiceRequest, Result,
    ServiceStreamContext,
};
use std::sync::Arc;

/// Admits an invocation's calls until it is dropped. Those still under way
/// then are not waited for.
pub(super) struct ProcessCalls {
    host: ProcessHost,
    instance: InstanceScope,
    activation: ActivationScope,
    invocation: InvocationScope,
}

impl ProcessCalls {
    /// Calls made through what `services` returns for the instance they are
    /// admitted under.
    pub fn new(
        runtime: switchy_async::runtime::Handle,
        services: impl FnOnce(bmux_plugin_runtime::PluginInstanceId) -> KernelServices,
    ) -> Result<Self> {
        let scope = |error: bmux_plugin_runtime::ScopeError| failure(error.to_string());
        let instance = InstanceScope::new(bmux_plugin_runtime::PluginRuntimeScopeId::new());
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .map_err(scope)?;
        activation.mark_active().map_err(scope)?;
        let invocation = activation.begin_invocation().map_err(scope)?;
        let dispatch = Arc::new(ProcessDispatch {
            services: services(instance.id()),
            holds_slot: crate::runtime::plugin_kernel::holds_host_slot(),
        });
        Ok(Self {
            host: ProcessHost {
                port: BoundHostServicePort::new(invocation.clone(), dispatch),
                runtime,
            },
            instance,
            activation,
            invocation,
        })
    }

    pub fn host(&self) -> ProcessHost {
        self.host.clone()
    }
}

impl Drop for ProcessCalls {
    fn drop(&mut self) {
        let _ = self.invocation.close();
        let _ = self.activation.close();
        let _ = self.instance.close();
        let (instance, activation) = (self.instance.clone(), self.activation.clone());
        let retire = move |invocation: &InvocationScope| {
            // Its outcome may be unknown, but there is no code to keep for it.
            let _ = invocation.resolve_cleanup();
            invocation.finish()?;
            activation.finish()?;
            instance.finish()
        };
        if retire(&self.invocation).is_err() {
            let invocation = self.invocation.clone();
            self.host.runtime.spawn(async move {
                let retired = match invocation.drain().await {
                    Ok(()) => retire(&invocation),
                    Err(error) => Err(error),
                };
                if let Err(error) = retired {
                    switchy_log::warn!(%error, "calls of a process plugin did not end");
                }
            });
        }
    }
}

/// [`KernelServices`] for calls that arrive on a thread of the plugin's worker,
/// which says nothing about the invocation they are made for.
struct ProcessDispatch {
    services: KernelServices,
    /// Whether that invocation holds a host slot while it waits for the
    /// plugin: its calls must not wait for one then.
    holds_slot: bool,
}

impl ProcessDispatch {
    fn held(
        &self,
        call: PluginFuture<'static, Result<Vec<u8>>>,
    ) -> PluginFuture<'static, Result<Vec<u8>>> {
        if self.holds_slot {
            Box::pin(crate::runtime::plugin_kernel::holding_host_slot(call))
        } else {
            call
        }
    }
}

impl HostServiceDispatch for ProcessDispatch {
    fn invoke(
        &self,
        invocation: &InvocationScope,
        request: HostServiceRequest<'_>,
    ) -> Result<Vec<u8>> {
        self.services.invoke(invocation, request)
    }

    fn invoke_async(
        &self,
        invocation: &InvocationScope,
        request: HostServiceOwnedRequest,
    ) -> PluginFuture<'static, Result<Vec<u8>>> {
        self.held(self.services.invoke_async(invocation, request))
    }

    fn invoke_stream_async(
        &self,
        invocation: &InvocationScope,
        request: HostServiceOwnedRequest,
        stream: ServiceStreamContext,
    ) -> PluginFuture<'static, Result<Vec<u8>>> {
        self.held(
            self.services
                .invoke_stream_async(invocation, request, stream),
        )
    }
}
