//! The contexts plugin's provider contract, run in both packaging modes by
//! `TestHost`: its generated providers keep context state across calls and
//! reach their sessions and clients dependencies through the host.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bmux_clients_plugin_api::clients_state;
use bmux_contexts_plugin_api::contexts_commands::{self, ContextAck};
use bmux_contexts_plugin_api::contexts_state::{self, ContextSelector};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_test::{Mode, TestHost};
use bmux_sessions_plugin_api::sessions_commands::{
    self, KillSessionError, NewSessionError, ReconcileError, RenameSessionError,
    SelectSessionError, SessionAck,
};
use bmux_sessions_plugin_api::sessions_state::SessionSelector;
use switchy_uuid::Uuid;

const CLIENT: Uuid = Uuid::from_u128(0xC1);

/// Sessions provider fake: allocates sessions and records what the contexts
/// plugin asked of it.
#[derive(Clone, Default)]
struct FakeSessions {
    calls: Arc<Mutex<Vec<String>>>,
}

impl FakeSessions {
    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

fn selected(selector: &SessionSelector) -> Uuid {
    selector.id.expect("contexts address sessions by id")
}

impl sessions_commands::v1::SessionsCommands for FakeSessions {
    async fn new_session(
        &self,
        _cx: &Call,
        name: Option<String>,
    ) -> author::Result<Result<SessionAck, NewSessionError>> {
        self.record(format!("new:{}", name.unwrap_or_default()));
        Ok(Ok(SessionAck { id: Uuid::new_v4() }))
    }

    async fn kill_session(
        &self,
        _cx: &Call,
        selector: SessionSelector,
        force_local: bool,
    ) -> author::Result<Result<SessionAck, KillSessionError>> {
        let id = selected(&selector);
        self.record(format!("kill:{id}:{force_local}"));
        Ok(Ok(SessionAck { id }))
    }

    async fn select_session(
        &self,
        _cx: &Call,
        selector: SessionSelector,
    ) -> author::Result<Result<SessionAck, SelectSessionError>> {
        let id = selected(&selector);
        self.record(format!("select:{id}"));
        Ok(Ok(SessionAck { id }))
    }

    async fn rename_session(
        &self,
        _cx: &Call,
        selector: SessionSelector,
        name: String,
    ) -> author::Result<Result<SessionAck, RenameSessionError>> {
        let id = selected(&selector);
        self.record(format!("rename:{id}:{name}"));
        Ok(Ok(SessionAck { id }))
    }

    async fn reconcile_client_membership(
        &self,
        _cx: &Call,
        _client_id: Uuid,
        _previous: Option<Uuid>,
        next: Option<Uuid>,
    ) -> author::Result<Result<SessionAck, ReconcileError>> {
        Ok(Ok(SessionAck {
            id: next.unwrap_or_else(Uuid::nil),
        }))
    }
}

/// Clients provider fake: every caller is `CLIENT`.
struct FakeClients;

fn summary() -> clients_state::ClientSummary {
    clients_state::ClientSummary {
        id: CLIENT,
        selected_session_id: None,
        selected_context_id: None,
        following_client_id: None,
        following_global: false,
    }
}

impl clients_state::v1::ClientsState for FakeClients {
    async fn list_clients(&self, _cx: &Call) -> author::Result<Vec<clients_state::ClientSummary>> {
        Ok(vec![summary()])
    }

    async fn current_client(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<clients_state::ClientSummary, clients_state::ClientQueryError>> {
        Ok(Ok(summary()))
    }
}

fn domain<T, E: std::fmt::Debug>(result: Result<T, E>) -> author::Result<T> {
    result.map_err(|error| author::Error::failed(format!("{error:?}")))
}

fn by_id(id: Uuid) -> ContextSelector {
    ContextSelector {
        id: Some(id),
        name: None,
    }
}

async fn contract(mode: Mode) -> author::Result<()> {
    let sessions = FakeSessions::default();
    let host = TestHost::new(mode)
        .fake::<dyn sessions_commands::v1::SessionsCommands, _>(sessions.clone())?
        .fake::<dyn clients_state::v1::ClientsState, _>(FakeClients)?
        .load(bmux_contexts_plugin::plugin_crate())
        .await?;
    // The bundled direct handle (fast path) and the checked codec serve the
    // same provider state.
    let commands = host.client::<contexts_commands::v1::Client>();
    let state = host.remote::<contexts_state::v1::Client>();

    let first: ContextAck = domain(
        commands
            .create_context(Some("first".into()), BTreeMap::new())
            .await?,
    )?;
    let second: ContextAck = domain(
        host.remote::<contexts_commands::v1::Client>()
            .create_context(Some("second".into()), BTreeMap::new())
            .await?,
    )?;
    let (first_session, second_session) = (first.session_id.unwrap(), second.session_id.unwrap());
    assert_eq!(
        sessions.calls(),
        [
            "new:first".to_string(),
            format!("select:{first_session}"),
            "new:second".to_string(),
            format!("select:{second_session}"),
        ]
    );

    let listed = state.list_contexts().await?;
    assert_eq!(listed.len(), 2);
    assert!(
        listed.iter().all(
            |context| context.attributes.get("workspace").map(String::as_str) == Some("default")
        )
    );
    assert_eq!(
        state.current_context().await?.map(|c| c.id),
        Some(second.id)
    );

    // Selecting by name reaches the bound session and moves the caller.
    let ack = domain(
        commands
            .select_context(ContextSelector {
                id: None,
                name: Some("first".into()),
            })
            .await?,
    )?;
    assert_eq!((ack.id, ack.session_id), (first.id, Some(first_session)));
    assert_eq!(state.current_context().await?.map(|c| c.id), Some(first.id));

    // Renaming renames the bound session too.
    domain(
        commands
            .rename_context(by_id(first.id), " renamed ".into())
            .await?,
    )?;
    let renamed = domain(state.get_context(by_id(first.id)).await?)?;
    assert_eq!(renamed.name.as_deref(), Some("renamed"));
    assert!(
        sessions
            .calls()
            .contains(&format!("rename:{first_session}:renamed"))
    );

    // Closing terminates the session first (forwarding `force`), then
    // forgets the context and reselects the caller's sibling.
    let closed = domain(commands.close_context(by_id(first.id), true).await?)?;
    assert_eq!(closed.session_id, Some(first_session));
    assert!(
        sessions
            .calls()
            .contains(&format!("kill:{first_session}:true"))
    );
    assert_eq!(
        state.current_context().await?.map(|c| c.id),
        Some(second.id)
    );
    assert!(matches!(
        state.get_context(by_id(first.id)).await?,
        Err(contexts_state::ContextQueryError::NotFound)
    ));
    assert!(matches!(
        commands.close_context(by_id(first.id), false).await?,
        Err(contexts_commands::CloseContextError::NotFound)
    ));
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn contexts_providers_keep_state_and_reach_dependencies_bundled() {
    contract(Mode::Bundled).await.unwrap();
}

/// Until the server stops reading this plugin's state in process, a dynamic
/// library of it is refused rather than loaded with state the server cannot
/// see.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dynamic_library_is_refused_as_bundled_only() {
    let refused = TestHost::new(Mode::Dylib)
        .load(bmux_contexts_plugin::plugin_crate())
        .await
        .err()
        .expect("a bundled-only plugin is refused as a dynamic library");
    assert!(refused.message.contains("bundled-only"), "{refused:?}");
}
