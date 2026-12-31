//! Activation-bound frontend prompt/action inboxes owned by one attach host.
#[cfg(test)]
#[path = "frontend_bindings_tests.rs"]
mod tests;
use bmux_plugin::{
    action_dispatch::{ActionDispatchInbox, ActionDispatchPort, AdmittedAction},
    prompt::{AdmittedPrompt, PromptInbox, PromptPort},
};
use bmux_plugin_runtime::{
    ActivationScope, InstanceScope, PluginConcurrencyConfig, PluginInstanceId, PluginRuntimeScopeId,
};
use std::collections::BTreeMap;
use switchy_async::stream::{FuturesUnordered, StreamExt};
use switchy_async::sync::mpsc;

struct OwnerInboxes {
    scope: ActivationScope,
    prompts: PromptInbox,
    actions: ActionDispatchInbox,
}
/// Host-owned receiver; no process-global channels or alternate activation tree.
pub struct FrontendBindings {
    installs: mpsc::BoundedReceiver<OwnerInboxes>,
    owners: BTreeMap<PluginInstanceId, OwnerInboxes>,
    /// What [`Self::waiting`] found, for [`Self::next`] to return.
    found: Option<FrontendEvent>,
}
/// Inject this registrar into the selected frontend's activation binder.
#[derive(Clone)]
pub struct FrontendBindingRegistrar {
    installs: mpsc::BoundedSender<OwnerInboxes>,
}

pub(super) enum FrontendEvent {
    Prompt(Box<AdmittedPrompt>),
    Action(AdmittedAction),
    OwnerClosed(PluginInstanceId),
}
enum InboxWake {
    Installed(Option<OwnerInboxes>),
    Event(Option<FrontendEvent>),
}

impl FrontendBindings {
    /// Construct bounded attachment-local wiring before frontend activation.
    #[must_use]
    pub fn channel() -> (FrontendBindingRegistrar, Self) {
        let (sender, installs) = mpsc::channel(32);
        (
            FrontendBindingRegistrar { installs: sender },
            Self {
                installs,
                owners: BTreeMap::new(),
                found: None,
            },
        )
    }
    /// Whether something was asked for, which [`Self::next`] then returns at once.
    ///
    /// This looks into the inboxes. Polling [`Self::next`] would not do: a receive may be pending
    /// though there is something, as when its task has used up its turn.
    ///
    /// # Errors
    /// As [`Self::next`].
    pub(super) fn waiting(&mut self) -> bmux_error::Result<bool> {
        while let Ok(installed) = self.installs.try_recv() {
            self.install(installed)?;
        }
        if self.found.is_none() {
            // A closed inbox is for `next` to report.
            self.found = self.owners.values_mut().find_map(|inbox| {
                if let Ok(Some(prompt)) = inbox.prompts.try_recv() {
                    return Some(FrontendEvent::Prompt(Box::new(prompt)));
                }
                let action = inbox.actions.try_recv().ok().flatten()?;
                Some(FrontendEvent::Action(action))
            });
        }
        Ok(self.found.is_some())
    }
    fn install(&mut self, installed: OwnerInboxes) -> bmux_error::Result<()> {
        let id = installed.scope.instance_id();
        bmux_error::ensure!(
            self.owners.len() < 32 && !self.owners.contains_key(&id),
            "frontend inbox owner duplicate or capacity exhausted"
        );
        self.owners.insert(id, installed);
        Ok(())
    }
    pub(super) async fn next(&mut self) -> bmux_error::Result<FrontendEvent> {
        if let Some(found) = self.found.take() {
            return Ok(found);
        }
        loop {
            let event = {
                let mut pending = FuturesUnordered::new();
                for (id, inbox) in &mut self.owners {
                    let id = *id;
                    pending.push(async move {
                        switchy_async::select! {
                            prompt = inbox.prompts.recv() => prompt.map_or(FrontendEvent::OwnerClosed(id), |prompt| FrontendEvent::Prompt(Box::new(prompt))),
                            action = inbox.actions.recv() => action.map_or(FrontendEvent::OwnerClosed(id), FrontendEvent::Action),
                        }
                    });
                }
                switchy_async::select! {
                    installed = self.installs.recv(), if !self.installs.is_closed() || !self.installs.is_empty() => InboxWake::Installed(installed),
                    event = pending.next(), if !pending.is_empty() => InboxWake::Event(event),
                    else => std::future::pending().await,
                }
            };
            match event {
                InboxWake::Installed(Some(installed)) => self.install(installed)?,
                InboxWake::Event(Some(event)) => {
                    if let FrontendEvent::OwnerClosed(id) = &event {
                        self.owners.remove(id);
                    }
                    return Ok(event);
                }
                InboxWake::Installed(None) | InboxWake::Event(None) => {}
            }
        }
    }
}
/// A frontend the embedding program itself owns.
///
/// The prompt and action ports it holds are served by the attachment it is
/// run with (`attach::run_with_client_and_frontend`), exactly as a plugin
/// frontend's are. Its activation closes when that attachment ends, so a
/// prompt the program still awaits then fails instead of waiting forever,
/// and its scope tree is then retired ([`EmbedderRetirement`]).
pub struct EmbedderFrontend {
    inboxes: OwnerInboxes,
    instance: InstanceScope,
}

/// Retires an embedder frontend's scope tree once its attachment ended, as
/// the loader retires a plugin frontend's: its activation is closed, drained
/// and finished, then its instance.
pub struct EmbedderRetirement {
    instance: InstanceScope,
    activation: ActivationScope,
}

impl EmbedderRetirement {
    /// Close, drain and finish the activation, then the instance, so no
    /// scope tree of this frontend remains in the process.
    ///
    /// # Errors
    /// Something still holds the frontend's scope after its attachment ended.
    pub async fn retire(self) -> bmux_error::Result<()> {
        // The host teardown bound plugin activations are retired within.
        let deadline = bmux_plugin_runtime::teardown_deadline();
        let failed = |error: bmux_plugin_runtime::ScopeError| {
            bmux_error::err!("embedder frontend retirement: {error}")
        };
        self.activation.close().map_err(failed)?;
        self.activation
            .drain_until(deadline)
            .await
            .map_err(failed)?;
        self.activation.finish().map_err(failed)?;
        self.instance.close().map_err(failed)?;
        self.instance.drain_until(deadline).await.map_err(failed)?;
        self.instance.finish().map_err(failed)
    }
}

impl EmbedderFrontend {
    /// A frontend and the prompt and action ports it serves.
    ///
    /// # Errors
    /// The frontend's activation or its channels could not be created.
    pub fn new() -> bmux_error::Result<(bmux_plugin::activation_ports::Ports, Self)> {
        let instance = InstanceScope::new(PluginRuntimeScopeId::new());
        instance
            .set_label(EMBEDDER_FRONTEND_LABEL)
            .map_err(|error| bmux_error::err!("embedder frontend activation: {error}"))?;
        let scope = instance
            .begin_activation(PluginConcurrencyConfig::Concurrent)
            .map_err(|error| bmux_error::err!("embedder frontend activation: {error}"))?;
        scope
            .mark_active()
            .map_err(|error| bmux_error::err!("embedder frontend activation: {error}"))?;
        let (prompt, prompts) = PromptPort::channel(scope.clone(), 16)?;
        let (action, actions) = ActionDispatchPort::channel(scope.clone(), 32)?;
        Ok((
            (prompt, action),
            Self {
                inboxes: OwnerInboxes {
                    scope,
                    prompts,
                    actions,
                },
                instance,
            },
        ))
    }

    /// The handle that retires this frontend's scope tree once the
    /// attachment it is run with has ended.
    #[must_use]
    pub fn retirement(&self) -> EmbedderRetirement {
        EmbedderRetirement {
            instance: self.instance.clone(),
            activation: self.inboxes.scope.clone(),
        }
    }
}

/// The label an embedder frontend's instance scope carries in diagnostics.
pub const EMBEDDER_FRONTEND_LABEL: &str = "bmux.embedder-frontend";

/// Closes an embedder frontend's activation when its attachment ends.
pub(super) struct EmbedderFrontendGuard(ActivationScope);

impl Drop for EmbedderFrontendGuard {
    fn drop(&mut self) {
        if let Err(error) = self.0.close() {
            switchy_log::debug!(%error, "embedder frontend already closed");
        }
    }
}

impl FrontendBindings {
    /// Serve `frontend`'s ports from this attachment until it ends.
    ///
    /// # Errors
    /// The attachment serves as many frontends as it can.
    pub(super) fn install_embedder(
        &mut self,
        frontend: EmbedderFrontend,
    ) -> bmux_error::Result<EmbedderFrontendGuard> {
        let guard = EmbedderFrontendGuard(frontend.inboxes.scope.clone());
        self.install(frontend.inboxes)?;
        Ok(guard)
    }
}

impl FrontendBindingRegistrar {
    /// The loader activation binder this attachment registers on the frontend
    /// instances it owns. The loader calls it with each actual activation
    /// scope; the minted ports are offered to that activation only, and their
    /// inboxes close when it deactivates.
    #[must_use]
    pub fn activation_binder(self) -> std::sync::Arc<bmux_plugin::ActivationBinder> {
        std::sync::Arc::new(
            move |scope: &ActivationScope,
                  capabilities: &bmux_plugin_sdk::definition::ActivationCapabilities| {
                let failure =
                    |details: String| bmux_plugin_sdk::PluginError::ServiceProtocol { details };
                let (prompt, actions) = self
                    .bind(scope.clone(), scope.instance_id())
                    .map_err(|error| failure(format!("{error:#}")))?;
                capabilities
                    .insert(prompt)
                    .map_err(|error| failure(error.message))?;
                capabilities
                    .insert(actions)
                    .map_err(|error| failure(error.message))
            },
        )
    }

    /// The caller supplies the actual loader-owned activation, never decoded IDs.
    ///
    /// # Errors
    /// Rejects cross-instance binding, closed scopes and full/disconnected hosts.
    pub fn bind(
        &self,
        scope: ActivationScope,
        instance: PluginInstanceId,
    ) -> bmux_error::Result<(PromptPort, ActionDispatchPort)> {
        bmux_error::ensure!(
            scope.instance_id() == instance,
            "frontend activation instance mismatch"
        );
        let (prompt, prompts) = PromptPort::channel(scope.clone(), 16)?;
        let (action, actions) = ActionDispatchPort::channel(scope.clone(), 32)?;
        self.installs
            .try_send(OwnerInboxes {
                scope,
                prompts,
                actions,
            })
            .map_err(|_| bmux_error::err!("frontend inbox registration full or disconnected"))?;
        Ok((prompt, action))
    }
}
