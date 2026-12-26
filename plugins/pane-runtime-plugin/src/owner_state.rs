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
//!
//! [`ClearedSelections`] are the clients the contexts plugin left with no
//! input target on purpose, which every keystroke checks: followed on its
//! `contexts-cleared-selections-v1` state channel rather than asked.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use bmux_contexts_plugin_api::{
    contexts_bindings_events_v1, contexts_bindings_v1, contexts_cleared_selections_v1,
};
use bmux_session_models::{ClientId, SessionId};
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
    /// Close `session`'s contexts and clear its clients' selections of it,
    /// recorded or not.
    fn release(&self, _session: SessionId) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::ready(()))
    }
    /// Every recorded session, in the order the records list them.
    fn list(&self) -> Pending<'_, Vec<SessionId>>;
    /// The name `session` is recorded with, if it has one.
    fn name(
        &self,
        _session: SessionId,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        Box::pin(std::future::ready(None))
    }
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
            self.release(session).await;
            Ok(true)
        })
    }

    fn release(&self, session: SessionId) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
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
        })
    }

    fn name(
        &self,
        session: SessionId,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        use bmux_sessions_plugin_api::sessions_state;
        Box::pin(async move {
            sessions_state::v1::Client::remote(self.0.clone())
                .get_session(sessions_state::SessionSelector {
                    id: Some(session.0),
                    name: None,
                })
                .await
                .ok()?
                .ok()?
                .name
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

type ClearedSelectionsState =
    switchy_async::sync::watch::Receiver<Arc<contexts_cleared_selections_v1::ClearedSelections>>;

/// The clients whose selection the contexts plugin cleared, as it last
/// published them: the publication itself, read in place. Nothing is cleared
/// while the contexts plugin is not running.
#[derive(Default)]
pub(crate) struct ClearedSelections(RwLock<Option<ClearedSelectionsState>>);

impl ClearedSelections {
    /// Whether `client` was left with no input target on purpose.
    pub(crate) fn cleared(&self, client: Uuid) -> bool {
        let Ok(followed) = self.0.read() else {
            return false;
        };
        followed.as_ref().is_some_and(|published| {
            // A closed channel's publisher stopped: its clears went with it.
            published.has_changed().is_ok() && published.borrow().client_ids.contains(&client)
        })
    }

    fn follow(&self, published: Option<ClearedSelectionsState>) {
        if let Ok(mut followed) = self.0.write() {
            *followed = published;
        }
    }
}

/// Keep `cleared` current for this activation: follow the contexts plugin's
/// cleared selections once it registers them, and again each time it
/// registers them anew (a restarted or late-loaded contexts plugin).
pub(crate) fn follow_cleared_selections(
    tasks: &bmux_plugin_sdk::HostAsyncHandle,
    bus: Arc<bmux_plugin::EventBus>,
    cleared: Arc<ClearedSelections>,
) -> Result<(), String> {
    use contexts_cleared_selections_v1::ClearedSelections as Published;
    tasks.spawn_background(
        "pane-runtime-cleared-selections",
        move |mut cancellation| async move {
            let kind = contexts_cleared_selections_v1::STATE_KIND;
            loop {
                let (_, published) = switchy_async::select! {
                    () = cancellation.cancelled() => return Ok(()),
                    ready = bus.subscribe_state_when_registered::<Published>(&kind) => match ready {
                        Ok(published) => published,
                        // Deactivation closes the activation's bus view; that can
                        // win the race with this task's cancellation.
                        Err(bmux_plugin::EventBusError::Closed) => return Ok(()),
                        Err(error) => return Err(error.to_string()),
                    }
                };
                let mut owner = published.clone();
                cleared.follow(Some(published));
                // Readers see each publication in place; this waits only for
                // the publisher to go.
                loop {
                    let changed = switchy_async::select! {
                        () = cancellation.cancelled() => return Ok(()),
                        changed = owner.changed() => changed,
                    };
                    if changed.is_err() {
                        break;
                    }
                }
                cleared.follow(None);
            }
        },
    )
}

/// Follow which clients are focused (`clients-watching-v1`) for the panes' focus events, each
/// time the clients plugin registers it. While it is not running, every client is.
pub(crate) fn follow_client_focus(
    tasks: &bmux_plugin_sdk::HostAsyncHandle,
    bus: Arc<bmux_plugin::EventBus>,
    host: crate::runtime::PaneRuntimeHost,
) -> Result<(), String> {
    use crate::runtime::focus_events::set_client_focus;
    use bmux_clients_plugin_api::clients_watching_v1::{STATE_KIND, Watching};

    let apply = move |watching: Option<&Watching>| {
        let clients = |ids: &[Uuid]| ids.iter().copied().map(ClientId).collect::<Vec<_>>();
        let watching = watching.map(|now| (clients(&now.watched), clients(&now.unwatched)));
        set_client_focus(
            &host,
            watching
                .as_ref()
                .map(|(watched, unwatched)| (watched.as_slice(), unwatched.as_slice())),
        );
    };
    tasks.spawn_background("pane-runtime-client-focus", move |mut cancellation| async move {
        let kind = STATE_KIND;
        loop {
            let (initial, mut published) = switchy_async::select! {
                () = cancellation.cancelled() => return Ok(()),
                ready = bus.subscribe_state_when_registered::<Watching>(&kind) => match ready {
                    Ok(ready) => ready,
                    // As for the cleared selections: the bus closed first.
                    Err(bmux_plugin::EventBusError::Closed) => return Ok(()),
                    Err(error) => return Err(error.to_string()),
                }
            };
            apply(Some(&initial));
            loop {
                let changed = switchy_async::select! {
                    () = cancellation.cancelled() => return Ok(()),
                    changed = published.changed() => changed,
                };
                if changed.is_err() {
                    break;
                }
                let watching = published.borrow_and_update().clone();
                apply(Some(&watching));
            }
            apply(None);
        }
    })
}

/// Keep attached-client local input fast paths coherent with out-of-band
/// selection changes published by the clients plugin (for example `follow`
/// or `set-current-session` moving a client away from its attached stream).
pub(crate) fn follow_client_selection_events(
    tasks: &bmux_plugin_sdk::HostAsyncHandle,
    bus: Arc<bmux_plugin::EventBus>,
    host: crate::runtime::PaneRuntimeHost,
) -> Result<(), String> {
    use bmux_clients_plugin_api::clients_events::{ClientEvent, EVENT_KIND};
    use switchy_async::sync::broadcast::error::RecvError;

    tasks.spawn_background(
        "pane-runtime-client-selection-events",
        move |mut cancellation| async move {
            let kind = EVENT_KIND;
            loop {
                let mut events = switchy_async::select! {
                    () = cancellation.cancelled() => return Ok(()),
                    ready = bus.subscribe_when_registered::<ClientEvent>(&kind) => match ready {
                        Ok(receiver) => receiver,
                        Err(bmux_plugin::EventBusError::Closed) => return Ok(()),
                        Err(error) => return Err(error.to_string()),
                    }
                };
                loop {
                    let next = switchy_async::select! {
                        () = cancellation.cancelled() => return Ok(()),
                        next = events.recv() => next,
                    };
                    match next {
                        Ok(event) => match event.as_ref() {
                            ClientEvent::SessionSelected {
                                client_id,
                                session_id,
                            }
                            | ClientEvent::FollowTargetChanged {
                                follower_client_id: client_id,
                                session_id,
                                ..
                            } => {
                                crate::handlers::attach_commands::invalidate_stream_selection_if_mismatched(
                                    &host,
                                    ClientId(*client_id),
                                    Some(SessionId(*session_id)),
                                );
                            }
                            ClientEvent::Detached { client_id } => {
                                crate::handlers::attach_commands::invalidate_stream_selection_if_mismatched(
                                    &host,
                                    ClientId(*client_id),
                                    None,
                                );
                            }
                            _ => {}
                        },
                        Err(RecvError::Lagged(_)) => {
                            crate::handlers::attach_commands::invalidate_all_stream_selections(
                                &host,
                            );
                        }
                        Err(RecvError::Closed) => break,
                    }
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn eventually(condition: impl Fn() -> bool) {
        for _ in 0..5000 {
            if condition() {
                return;
            }
            bmux_plugin_sdk::rt::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        panic!("condition never held");
    }

    fn publish(bus: &bmux_plugin::EventBus, clients: &[Uuid]) {
        bus.publish_state(
            &contexts_cleared_selections_v1::STATE_KIND,
            contexts_cleared_selections_v1::ClearedSelections {
                client_ids: clients.to_vec(),
            },
        )
        .unwrap();
    }

    /// A contexts plugin activation: a view of `root` registering the
    /// cleared selections, which go when it is dropped.
    fn contexts_plugin(
        root: &Arc<bmux_plugin::EventBus>,
        clients: &[Uuid],
    ) -> Arc<bmux_plugin::EventBus> {
        let activation = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::from_uuid(Uuid::from_u128(9)),
        )
        .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
        .unwrap();
        let view = root.scoped(activation);
        drop(view.register_state_channel(
            contexts_cleared_selections_v1::STATE_KIND,
            contexts_cleared_selections_v1::ClearedSelections {
                client_ids: clients.to_vec(),
            },
        ));
        view
    }

    #[switchy_async::test]
    async fn cleared_selections_follow_a_late_restarted_or_stopped_contexts_plugin() {
        let client = Uuid::from_u128(1);
        let other = Uuid::from_u128(2);
        let bus = Arc::new(bmux_plugin::EventBus::new());
        let cleared = Arc::new(ClearedSelections::default());
        let tasks = bmux_plugin_runtime::background::BackgroundTasks::new();
        follow_cleared_selections(
            &bmux_plugin_sdk::HostAsyncHandle::new(tasks.clone()),
            Arc::clone(&bus),
            Arc::clone(&cleared),
        )
        .unwrap();
        // Nothing is cleared before the contexts plugin loads.
        assert!(!cleared.cleared(client));

        // A late contexts plugin is followed from its current publication.
        let contexts = contexts_plugin(&bus, &[client]);
        eventually(|| cleared.cleared(client)).await;
        // Each publication is read in place, with no wait for the follower.
        publish(&contexts, &[other]);
        assert!(!cleared.cleared(client) && cleared.cleared(other));
        publish(&contexts, &[]);
        assert!(!cleared.cleared(other));

        // A stopped one takes its clears with it at once.
        publish(&contexts, &[client]);
        drop(contexts);
        assert!(!cleared.cleared(client));

        // A restarted one is followed again.
        let contexts = contexts_plugin(&bus, &[other]);
        eventually(|| cleared.cleared(other)).await;
        publish(&contexts, &[client]);
        assert!(cleared.cleared(client) && !cleared.cleared(other));
    }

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
