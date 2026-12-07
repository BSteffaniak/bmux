//! What the pane runtime keeps and changes of state other plugins own.
//!
//! [`SessionRecords`] are the sessions plugin's records of the sessions the
//! pane runtime runs: recorded before a new session's runtime is published,
//! and forgotten (with the session's contexts and client selections) when it
//! ends. A simulation records them in a deterministic fake.
//!
//! [`SessionContexts`] is a copy of which context runs each session, read
//! by synchronous code (attach scenes, layout announcements, per-window
//! floating panes) that cannot await the contexts plugin. It is seeded at
//! activation and re-read from `contexts-bindings-v1.list-session-bindings`
//! whenever `contexts-bindings-events-v1` says the bindings may have changed.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use bmux_contexts_plugin_api::{contexts_bindings_events_v1, contexts_bindings_v1};
use bmux_session_models::SessionId;
use switchy_thread::sync::{Arc, RwLock};
use switchy_uuid::Uuid;

/// What a [`SessionRecords`] call answers, once it is done.
pub(crate) type Pending<'a, T> = Pin<Box<dyn Future<Output = bmux_error::Result<T>> + Send + 'a>>;

/// The records of the sessions this runtime runs.
pub(crate) trait SessionRecords: Send + Sync {
    /// Record `session`, about to be published. Fails when it is recorded
    /// already or nothing keeps records.
    fn record(&self, session: SessionId, name: Option<String>) -> Pending<'_, ()>;
    /// Forget `session`, which ended or was never published, with its
    /// contexts and its clients' selections of it. False (and nothing else
    /// changed) when it was not recorded.
    fn forget(&self, session: SessionId) -> Pending<'_, bool>;
    /// Every recorded session, in the order the records list them.
    fn list(&self) -> Pending<'_, Vec<SessionId>>;
}

/// No records are kept: without a sessions plugin no session can be made.
pub(crate) struct NoRecords;

impl SessionRecords for NoRecords {
    fn record(&self, _session: SessionId, _name: Option<String>) -> Pending<'_, ()> {
        Box::pin(std::future::ready(Err(bmux_error::err!(
            "no sessions plugin keeps session records"
        ))))
    }

    fn forget(&self, _session: SessionId) -> Pending<'_, bool> {
        Box::pin(std::future::ready(Ok(false)))
    }

    fn list(&self) -> Pending<'_, Vec<SessionId>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }
}

/// The records the owners keep, reached through the activation's host
/// services: the sessions plugin's records, the contexts plugin's contexts
/// and the clients plugin's selections.
pub(crate) struct OwnerRecords(pub(crate) bmux_plugin_sdk::PluginHostServices);

impl SessionRecords for OwnerRecords {
    fn record(&self, session: SessionId, name: Option<String>) -> Pending<'_, ()> {
        use bmux_sessions_plugin_api::sessions_records_v1;
        Box::pin(async move {
            sessions_records_v1::v1::Client::remote(self.0.clone())
                .record_session(session.0, name)
                .await
                .map_err(|error| bmux_error::err!("recording session {}: {error}", session.0))?
                .map(|_| ())
                .map_err(|error| bmux_error::err!("recording session {}: {error:?}", session.0))
        })
    }

    fn forget(&self, session: SessionId) -> Pending<'_, bool> {
        use bmux_sessions_plugin_api::sessions_records_v1::{self, RecordError};
        Box::pin(async move {
            match sessions_records_v1::v1::Client::remote(self.0.clone())
                .forget_session(session.0)
                .await
                .map_err(|error| bmux_error::err!("forgetting session {}: {error}", session.0))?
            {
                Ok(_) => {}
                Err(RecordError::NotFound) => return Ok(false),
                Err(error) => {
                    bmux_error::bail!("forgetting session {}: {error:?}", session.0)
                }
            }
            // Without a contexts or clients plugin there is nothing to clean.
            if let Err(error) =
                bmux_contexts_plugin_api::contexts_session_removal_v1::v1::Client::remote(
                    self.0.clone(),
                )
                .close_for_session(session.0)
                .await
            {
                switchy_log::warn!(%error, session_id = %session.0, "ended session's contexts not closed");
            }
            if let Err(error) =
                bmux_clients_plugin_api::clients_session_removal_v1::v1::Client::remote(
                    self.0.clone(),
                )
                .clear_for_session(session.0)
                .await
            {
                switchy_log::warn!(%error, session_id = %session.0, "ended session's selections not cleared");
            }
            Ok(true)
        })
    }

    fn list(&self) -> Pending<'_, Vec<SessionId>> {
        Box::pin(async move {
            Ok(
                bmux_sessions_plugin_api::sessions_state::v1::Client::remote(self.0.clone())
                    .list_sessions()
                    .await
                    .map_err(|error| bmux_error::err!("listing sessions: {error}"))?
                    .into_iter()
                    .map(|session| SessionId(session.id))
                    .collect(),
            )
        })
    }
}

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
