//! What the pane runtime keeps of state other plugins own.
//!
//! [`SessionContexts`] is a copy of which context runs each session, read
//! by synchronous code (attach scenes, layout announcements, per-window
//! floating panes) that cannot await the contexts plugin. It is seeded at
//! activation and re-read from `contexts-bindings-v1.list-session-bindings`
//! whenever `contexts-bindings-events-v1` says the bindings may have changed.

use std::collections::BTreeMap;

use bmux_contexts_plugin_api::{contexts_bindings_events_v1, contexts_bindings_v1};
use bmux_session_models::SessionId;
use switchy_thread::sync::{Arc, RwLock};
use switchy_uuid::Uuid;

/// Which context runs each session, as the contexts plugin last listed them
/// (context to session). Empty without a contexts plugin.
#[derive(Debug, Default)]
pub(crate) struct SessionContexts(RwLock<BTreeMap<Uuid, SessionId>>);

impl SessionContexts {
    /// The context bound to `session`, if any: the lowest bound context id,
    /// as the contexts plugin itself answers.
    pub(crate) fn context_for(&self, session: SessionId) -> Option<Uuid> {
        self.0.read().ok().and_then(|bindings| {
            bindings
                .iter()
                .find_map(|(context, bound)| (*bound == session).then_some(*context))
        })
    }

    fn replace(&self, bindings: Vec<contexts_bindings_v1::ContextSessionBinding>) {
        let bindings = bindings
            .into_iter()
            .map(|binding| (binding.context_id, SessionId(binding.session_id)))
            .collect();
        if let Ok(mut held) = self.0.write() {
            *held = bindings;
        }
    }

    /// Re-read every binding from the contexts plugin; a failed read keeps
    /// the last copy.
    async fn refresh(&self, owners: &bmux_plugin_sdk::PluginHostServices) {
        match contexts_bindings_v1::v1::Client::remote(owners.clone())
            .list_session_bindings()
            .await
        {
            Ok(bindings) => self.replace(bindings),
            Err(error) => {
                switchy_log::debug!(%error, "pane runtime kept its session bindings: read failed");
            }
        }
    }
}

/// Keep `contexts` current for this activation: subscribe to binding
/// changes once the contexts plugin registers them, read every binding,
/// then read them again after each change (announcements that queued up
/// while a read ran need only one more read).
pub(crate) fn follow_session_contexts(
    tasks: &bmux_plugin_sdk::HostAsyncHandle,
    bus: Arc<bmux_plugin::EventBus>,
    owners: bmux_plugin_sdk::PluginHostServices,
    contexts: Arc<SessionContexts>,
) -> Result<(), String> {
    use contexts_bindings_events_v1::BindingsEvent;
    use switchy_async::sync::broadcast::error::{RecvError, TryRecvError};
    tasks.spawn_background(
        "pane-runtime-session-contexts",
        move |mut cancellation| async move {
            let kind = contexts_bindings_events_v1::EVENT_KIND;
            let mut announcements = switchy_async::select! {
                () = cancellation.cancelled() => return Ok(()),
                ready = bus.subscribe_when_registered::<BindingsEvent>(&kind) => match ready {
                    Ok(receiver) => receiver,
                    // Deactivation closes the activation's bus view; that can
                    // win the race with this task's cancellation.
                    Err(bmux_plugin::EventBusError::Closed) => return Ok(()),
                    Err(error) => return Err(error.to_string()),
                }
            };
            loop {
                contexts.refresh(&owners).await;
                let next = switchy_async::select! {
                    () = cancellation.cancelled() => return Ok(()),
                    next = announcements.recv() => next,
                };
                if matches!(next, Err(RecvError::Closed)) {
                    return Ok(());
                }
                // One read covers every change announced so far.
                loop {
                    match announcements.try_recv() {
                        Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Closed) => return Ok(()),
                    }
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_reads_its_lowest_bound_context() {
        let contexts = SessionContexts::default();
        let session = SessionId(Uuid::from_u128(7));
        contexts.replace(vec![
            contexts_bindings_v1::ContextSessionBinding {
                context_id: Uuid::from_u128(3),
                session_id: session.0,
            },
            contexts_bindings_v1::ContextSessionBinding {
                context_id: Uuid::from_u128(2),
                session_id: session.0,
            },
            contexts_bindings_v1::ContextSessionBinding {
                context_id: Uuid::from_u128(1),
                session_id: Uuid::from_u128(8),
            },
        ]);
        assert_eq!(contexts.context_for(session), Some(Uuid::from_u128(2)));
        contexts.replace(Vec::new());
        assert_eq!(contexts.context_for(session), None);
    }
}
