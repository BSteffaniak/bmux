//! The clients plugin's generated providers and command handlers, run in
//! both packaging modes by `TestHost`.
//!
//! The host has no server: the test's calls carry no client identity, so
//! every caller-scoped operation answers `no current client`, and nothing
//! reaches the kernel. The host still tells the plugin of connections
//! (`bmux.host.connections/v1`), as a server does. That still proves
//! each provided interface is declared, routed and answered (directly when
//! bundled, as checked frames from a dynamic library).

use bmux_clients_plugin_api::{
    clients_identity, clients_presence_commands_v1, clients_presence_state_v1,
    clients_selection_state_v1, clients_state,
};
use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost};
use switchy_uuid::Uuid;

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_clients_plugin::plugin_crate())
        .await?;

    // Activation registered the follow state: an empty, readable list.
    let state = host.client::<clients_state::v1::Client>();
    assert_eq!(state.list_clients().await?, Vec::new());
    assert_eq!(
        host.remote::<clients_state::v1::Client>()
            .current_client()
            .await?,
        Err(clients_state::ClientQueryError::NoCurrentClient)
    );
    assert_eq!(
        host.remote::<clients_presence_state_v1::v1::Client>()
            .list_presence()
            .await?,
        Vec::new()
    );
    assert_eq!(
        host.remote::<clients_presence_commands_v1::v1::Client>()
            .set_terminal_focus(false)
            .await?,
        Err(clients_presence_commands_v1::PresenceError::NoCurrentClient)
    );
    assert_eq!(
        host.remote::<clients_selection_state_v1::v1::Client>()
            .current()
            .await?,
        Err(clients_selection_state_v1::SelectionError::NoCurrentClient)
    );
    assert_eq!(
        host.remote::<clients_identity::v1::Client>()
            .current_principal()
            .await?,
        Err(clients_identity::IdentityError::NoCurrentClient)
    );

    // The host tells the plugin of a connection and its end.
    let client = Uuid::from_u128(0xC1);
    host.connect(client, Uuid::from_u128(0x9)).await?;
    let listed = state.list_clients().await?;
    assert_eq!(
        listed.iter().map(|summary| summary.id).collect::<Vec<_>>(),
        [client]
    );
    host.disconnect(client).await?;
    assert_eq!(state.list_clients().await?, Vec::new());

    // Hand-declared commands run through the generated handler trait; their
    // argument validation fails before any host call.
    let refused = host
        .command("bmux.clients", "unfollow", &["--client", "not-a-uuid"])
        .await;
    assert!(
        refused.is_err_and(|error| error.message.contains("--client must be a UUID")),
        "an invalid follower is refused"
    );
    // The follow observer waits for the contexts event channel through the
    // activation's bus in both modes and stops cleanly at deactivation.
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_contract_bundled() {
    contract(Mode::Bundled).await.unwrap();
}

// Not in simulator builds: a dynamic library is a real build, with the real clock and tasks.
#[cfg(not(feature = "simulator"))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_contract_dylib() {
    contract(Mode::Dylib).await.unwrap();
}

// ── Selection reconciliation ─────────────────────────────────────────

mod reconciliation {
    use super::*;
    use bmux_clients_plugin_api::{
        clients_commands, clients_selection_commands_v1, clients_selection_state_v1,
    };
    use bmux_contexts_plugin_api::contexts_bindings_v1::{self, ContextSessionBinding};
    use bmux_contexts_plugin_api::contexts_commands::{ContextAck, SelectContextError};
    use bmux_contexts_plugin_api::{contexts_client_selection_v1, contexts_selection_record_v1};
    use bmux_plugin_sdk::author::Call;
    use bmux_sessions_plugin_api::sessions_commands::{
        self, KillSessionError, NewSessionError, ReconcileError, RenameSessionError,
        SelectSessionError, SessionAck,
    };
    use bmux_sessions_plugin_api::sessions_state::{
        self, SessionQueryError, SessionSelector, SessionSummary,
    };
    use std::sync::{Arc, Mutex};

    pub const CONTEXT: Uuid = Uuid::from_u128(0xC7);
    pub const SESSION: Uuid = Uuid::from_u128(0x5E);
    pub const OTHER_SESSION: Uuid = Uuid::from_u128(0x5F);

    /// What the clients plugin asked of contexts and sessions, in order.
    #[derive(Clone, Default)]
    pub struct Recorded(Arc<Mutex<Vec<String>>>);

    impl Recorded {
        fn push(&self, call: String) {
            self.0.lock().unwrap().push(call);
        }

        pub fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    fn short(id: Option<Uuid>) -> String {
        id.map_or_else(|| "-".into(), |id| format!("{:x}", id.as_u128()))
    }

    /// Sessions fake: `SESSION` and `OTHER_SESSION` exist; membership moves
    /// are recorded.
    #[derive(Clone)]
    pub struct Sessions(pub Recorded);

    impl sessions_state::v1::SessionsState for Sessions {
        async fn list_sessions(&self, _cx: &Call) -> author::Result<Vec<SessionSummary>> {
            Ok(Vec::new())
        }

        async fn get_session(
            &self,
            _cx: &Call,
            selector: SessionSelector,
        ) -> author::Result<Result<SessionSummary, SessionQueryError>> {
            Ok(match selector.id {
                Some(id) if id == SESSION || id == OTHER_SESSION => Ok(SessionSummary {
                    id,
                    name: None,
                    client_count: 0,
                }),
                _ => Err(SessionQueryError::NotFound),
            })
        }
    }

    impl sessions_commands::v1::SessionsCommands for Sessions {
        async fn new_session(
            &self,
            _cx: &Call,
            _name: Option<String>,
        ) -> author::Result<Result<SessionAck, NewSessionError>> {
            unreachable!("the clients plugin creates no sessions")
        }

        async fn kill_session(
            &self,
            _cx: &Call,
            _selector: SessionSelector,
            _force_local: bool,
        ) -> author::Result<Result<SessionAck, KillSessionError>> {
            unreachable!("the clients plugin kills no sessions")
        }

        async fn select_session(
            &self,
            _cx: &Call,
            _selector: SessionSelector,
        ) -> author::Result<Result<SessionAck, SelectSessionError>> {
            unreachable!("the clients plugin selects through its reconciler")
        }

        async fn rename_session(
            &self,
            _cx: &Call,
            _selector: SessionSelector,
            _name: String,
        ) -> author::Result<Result<SessionAck, RenameSessionError>> {
            unreachable!("the clients plugin renames no sessions")
        }

        async fn reconcile_client_membership(
            &self,
            _cx: &Call,
            client_id: Uuid,
            previous: Option<Uuid>,
            next: Option<Uuid>,
        ) -> author::Result<Result<SessionAck, ReconcileError>> {
            self.0.push(format!(
                "member:{}:{}->{}",
                short(Some(client_id)),
                short(previous),
                short(next)
            ));
            Ok(Ok(SessionAck {
                id: next.unwrap_or_else(Uuid::nil),
            }))
        }
    }

    /// Contexts fake: `CONTEXT` runs `SESSION`; selections are recorded.
    #[derive(Clone)]
    pub struct Contexts(pub Recorded);

    impl contexts_bindings_v1::v1::ContextsBindingsV1 for Contexts {
        async fn list_session_bindings(
            &self,
            _cx: &Call,
        ) -> author::Result<Vec<ContextSessionBinding>> {
            Ok(vec![ContextSessionBinding {
                context_id: CONTEXT,
                session_id: SESSION,
            }])
        }

        async fn selected_for_client(
            &self,
            _cx: &Call,
            _client_id: Uuid,
        ) -> author::Result<Option<Uuid>> {
            Ok(None)
        }
    }

    impl contexts_selection_record_v1::v1::ContextsSelectionRecordV1 for Contexts {
        async fn record_for_client(
            &self,
            _cx: &Call,
            client_id: Uuid,
            context_id: Uuid,
        ) -> author::Result<bool> {
            self.0.push(format!(
                "record:{}:{}",
                short(Some(client_id)),
                short(Some(context_id))
            ));
            Ok(true)
        }
    }

    impl contexts_client_selection_v1::v1::ContextsClientSelectionV1 for Contexts {
        async fn select_for_client(
            &self,
            _cx: &Call,
            client_id: Uuid,
            context_id: Uuid,
        ) -> author::Result<Result<ContextAck, SelectContextError>> {
            self.0.push(format!(
                "select:{}:{}",
                short(Some(client_id)),
                short(Some(context_id))
            ));
            Ok(Ok(ContextAck {
                id: context_id,
                session_id: Some(SESSION),
            }))
        }

        async fn clear_for_client(
            &self,
            _cx: &Call,
            _client_id: Uuid,
        ) -> author::Result<Result<bool, SelectContextError>> {
            unreachable!("the clients plugin clears no context selection")
        }
    }

    pub async fn host(mode: Mode, recorded: &Recorded) -> author::Result<TestHost> {
        TestHost::new(mode)
            .fake::<dyn sessions_state::v1::SessionsState, _>(Sessions(recorded.clone()))?
            .fake::<dyn sessions_commands::v1::SessionsCommands, _>(Sessions(recorded.clone()))?
            .fake::<dyn contexts_bindings_v1::v1::ContextsBindingsV1, _>(Contexts(
                recorded.clone(),
            ))?
            .fake::<dyn contexts_client_selection_v1::v1::ContextsClientSelectionV1, _>(Contexts(
                recorded.clone(),
            ))?
            .fake::<dyn contexts_selection_record_v1::v1::ContextsSelectionRecordV1, _>(Contexts(
                recorded.clone(),
            ))?
            .load(bmux_clients_plugin::plugin_crate())
            .await
    }

    /// Every change of a client's selected target reaches the plugins that
    /// own its effects before the call that made it returns: its context is
    /// recorded (silently: it already shows that target) and its session
    /// membership moves.
    pub async fn selection_changes_reach_contexts_and_sessions(mode: Mode) -> author::Result<()> {
        let recorded = Recorded::default();
        let host = host(mode, &recorded).await?;
        let client = Uuid::from_u128(0xC1);
        host.connect(client, Uuid::from_u128(0x9)).await?;
        let commands = host.remote_as_client::<clients_selection_commands_v1::v1::Client>(client);
        let state = host.remote_as_client::<clients_selection_state_v1::v1::Client>(client);
        let committed = |revision| commands.commit(revision, Some(CONTEXT), Some(SESSION));

        // An attach commits the client's own selection.
        let current = state.current().await?.expect("a connected client");
        let reserved = commands.begin(current.revision).await?.expect("reserved");
        assert_eq!(
            recorded.take(),
            Vec::<String>::new(),
            "a reservation moves nothing"
        );
        committed(reserved.revision).await?.expect("committed");
        assert_eq!(recorded.take(), ["record:c1:c7", "member:c1:-->5e"]);

        // A committed context must run the committed session.
        let current = state.current().await?.expect("a connected client");
        let reserved = commands.begin(current.revision).await?.expect("reserved");
        assert_eq!(
            commands
                .commit(reserved.revision, Some(CONTEXT), Some(OTHER_SESSION))
                .await?,
            Err(clients_selection_state_v1::SelectionError::InvalidTarget)
        );
        // Recovery abandons the selection: the client leaves its session.
        commands
            .recover(reserved.revision)
            .await?
            .expect("recovered");
        assert_eq!(recorded.take(), ["member:c1:5e->-"]);

        // Setting the current session moves membership; no context changes.
        host.remote_as_client::<clients_commands::v1::Client>(client)
            .set_current_session(OTHER_SESSION)
            .await?
            .expect("session set");
        assert_eq!(recorded.take(), ["member:c1:-->5f"]);

        host.disconnect(client).await?;
        host.shutdown().await
    }

    /// A client that detaches and attaches again on one connection: the
    /// detach leaves its session, and the re-attach records its context and
    /// joins the session again, as a first attach does.
    pub async fn detach_and_reattach_within_one_connection(mode: Mode) -> author::Result<()> {
        let recorded = Recorded::default();
        let host = host(mode, &recorded).await?;
        let client = Uuid::from_u128(0xC1);
        host.connect(client, Uuid::from_u128(0x9)).await?;
        let commands = host.remote_as_client::<clients_selection_commands_v1::v1::Client>(client);
        let state = host.remote_as_client::<clients_selection_state_v1::v1::Client>(client);
        let attach = || async {
            let current = state.current().await?.expect("a connected client");
            let reserved = commands.begin(current.revision).await?.expect("reserved");
            commands
                .commit(reserved.revision, Some(CONTEXT), Some(SESSION))
                .await?
                .expect("committed");
            author::Result::Ok(())
        };

        attach().await?;
        assert_eq!(recorded.take(), ["record:c1:c7", "member:c1:-->5e"]);

        // Detaching abandons the selection: the client leaves its session;
        // its context stays recorded until something else selects one.
        let current = state.current().await?.expect("a connected client");
        let reserved = commands.begin(current.revision).await?.expect("reserved");
        commands
            .recover(reserved.revision)
            .await?
            .expect("recovered");
        assert_eq!(recorded.take(), ["member:c1:5e->-"]);
        let detached = state.current().await?.expect("still connected");
        assert_eq!((detached.context_id, detached.session_id), (None, None));

        // Attaching again on the same connection re-records the context and
        // rejoins the session.
        attach().await?;
        assert_eq!(recorded.take(), ["record:c1:c7", "member:c1:-->5e"]);
        let attached = state.current().await?.expect("still connected");
        assert_eq!(
            (attached.context_id, attached.session_id),
            (Some(CONTEXT), Some(SESSION))
        );

        host.disconnect(client).await?;
        host.shutdown().await
    }
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn selection_changes_reach_contexts_and_sessions_bundled() {
    reconciliation::selection_changes_reach_contexts_and_sessions(Mode::Bundled)
        .await
        .unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_and_reattach_within_one_connection_bundled() {
    reconciliation::detach_and_reattach_within_one_connection(Mode::Bundled)
        .await
        .unwrap();
}

// Not in simulator builds: a dynamic library is a real build, with the real clock and tasks.
#[cfg(not(feature = "simulator"))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn selection_changes_reach_contexts_and_sessions_dylib() {
    reconciliation::selection_changes_reach_contexts_and_sessions(Mode::Dylib)
        .await
        .unwrap();
}

// Not in simulator builds: a dynamic library is a real build, with the real clock and tasks.
#[cfg(not(feature = "simulator"))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_and_reattach_within_one_connection_dylib() {
    reconciliation::detach_and_reattach_within_one_connection(Mode::Dylib)
        .await
        .unwrap();
}
