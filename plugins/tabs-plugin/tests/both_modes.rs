//! The tabs plugin's generated providers and command handlers, run in both
//! packaging modes by `TestHost` against fake contexts, workspaces and
//! clients providers.
//!
//! The host gives each plugin an installation data directory and the host
//! storage primitive, so the shared tab order persists across calls. Calls
//! carry no client identity, so caller-scoped personal views answer
//! `no-principal`.
//!
//! Both modes publish the tab list on the activation's event bus (a dynamic
//! artifact reaches the host's over plug-rt).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bmux_clients_plugin_api::clients_identity::{
    self, IdentityError, LocalPrincipal, StreamProvenance,
};
use bmux_contexts_plugin_api::contexts_bindings_v1::{self, ContextSessionBinding};
use bmux_contexts_plugin_api::contexts_commands::{
    self, CloseContextError, ContextAck, CreateContextError, RenameContextError,
    SelectContextError, SetContextAttributesError,
};
use bmux_contexts_plugin_api::contexts_creation_order_v1::{self, ContextCreationOrder};
use bmux_contexts_plugin_api::contexts_state::{
    self, ContextQueryError, ContextSelector, ContextSummary,
};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_sessions_plugin_api::sessions_state::{
    self, SessionQueryError, SessionSelector, SessionSummary,
};
use bmux_tabs_plugin_api::tabs_commands::{
    self, PaneDirection, PaneMutationError, Selector, TabMovePlacement,
};
use bmux_tabs_plugin_api::tabs_personal_views::{self, PersonalViewError};
use bmux_tabs_plugin_api::{tabs_catalog_v1, tabs_list, tabs_session_commands, tabs_state};
use bmux_workspaces_plugin_api::whole_sessions_state_v1;
use bmux_workspaces_plugin_api::workspaces_state::{
    self, WorkspaceQueryError, WorkspaceSelector, WorkspaceSummary,
};
use switchy_uuid::Uuid;

const ALPHA: Uuid = Uuid::from_u128(0xA1);
const BETA: Uuid = Uuid::from_u128(0xB2);

/// Contexts provider fake: the live tabs, in creation order, and the
/// selected one.
#[derive(Clone)]
struct FakeContexts {
    contexts: Arc<Mutex<Vec<ContextSummary>>>,
    selected: Arc<Mutex<Option<Uuid>>>,
}

impl FakeContexts {
    fn new() -> Self {
        Self::with_tabs(&[(ALPHA, "alpha"), (BETA, "beta")])
    }

    /// Live tabs created in the order given; the first is selected.
    fn with_tabs(tabs: &[(Uuid, &str)]) -> Self {
        let contexts = tabs
            .iter()
            .map(|&(id, name)| ContextSummary {
                id,
                name: Some(name.into()),
                attributes: BTreeMap::new(),
            })
            .collect();
        Self {
            contexts: Arc::new(Mutex::new(contexts)),
            selected: Arc::new(Mutex::new(tabs.first().map(|&(id, _)| id))),
        }
    }

    fn find(&self, selector: &ContextSelector) -> Option<ContextSummary> {
        self.contexts
            .lock()
            .unwrap()
            .iter()
            .find(|context| {
                selector.id.map_or_else(
                    || selector.name.is_some() && context.name == selector.name,
                    |id| context.id == id,
                )
            })
            .cloned()
    }

    fn selected(&self) -> Option<Uuid> {
        *self.selected.lock().unwrap()
    }
}

const fn ack(id: Uuid) -> ContextAck {
    ContextAck {
        id,
        session_id: None,
    }
}

impl contexts_creation_order_v1::v1::ContextsCreationOrderV1 for FakeContexts {
    async fn list_creation_order(&self, _cx: &Call) -> author::Result<Vec<ContextCreationOrder>> {
        Ok(self
            .contexts
            .lock()
            .unwrap()
            .iter()
            .zip(0..)
            .map(|(context, creation_order)| ContextCreationOrder {
                context_id: context.id,
                creation_order: Some(creation_order),
            })
            .collect())
    }
}

impl contexts_state::v1::ContextsState for FakeContexts {
    async fn list_contexts(&self, _cx: &Call) -> author::Result<Vec<ContextSummary>> {
        Ok(self.contexts.lock().unwrap().clone())
    }

    async fn get_context(
        &self,
        _cx: &Call,
        selector: ContextSelector,
    ) -> author::Result<Result<ContextSummary, ContextQueryError>> {
        Ok(self.find(&selector).ok_or(ContextQueryError::NotFound))
    }

    async fn current_context(&self, _cx: &Call) -> author::Result<Option<ContextSummary>> {
        Ok(self.selected().and_then(|id| {
            self.find(&ContextSelector {
                id: Some(id),
                name: None,
            })
        }))
    }
}

impl contexts_commands::v1::ContextsCommands for FakeContexts {
    async fn create_context(
        &self,
        _cx: &Call,
        name: Option<String>,
        attributes: BTreeMap<String, String>,
    ) -> author::Result<Result<ContextAck, CreateContextError>> {
        let id = Uuid::new_v4();
        self.contexts.lock().unwrap().push(ContextSummary {
            id,
            name,
            attributes,
        });
        Ok(Ok(ack(id)))
    }

    async fn select_context(
        &self,
        _cx: &Call,
        selector: ContextSelector,
    ) -> author::Result<Result<ContextAck, SelectContextError>> {
        let Some(context) = self.find(&selector) else {
            return Ok(Err(SelectContextError::NotFound));
        };
        *self.selected.lock().unwrap() = Some(context.id);
        Ok(Ok(ack(context.id)))
    }

    async fn close_context(
        &self,
        _cx: &Call,
        selector: ContextSelector,
        _force: bool,
    ) -> author::Result<Result<ContextAck, CloseContextError>> {
        let Some(context) = self.find(&selector) else {
            return Ok(Err(CloseContextError::NotFound));
        };
        self.contexts
            .lock()
            .unwrap()
            .retain(|candidate| candidate.id != context.id);
        Ok(Ok(ack(context.id)))
    }

    async fn rename_context(
        &self,
        _cx: &Call,
        selector: ContextSelector,
        name: String,
    ) -> author::Result<Result<ContextAck, RenameContextError>> {
        let Some(context) = self.find(&selector) else {
            return Ok(Err(RenameContextError::NotFound));
        };
        for candidate in self.contexts.lock().unwrap().iter_mut() {
            if candidate.id == context.id {
                candidate.name = Some(name.clone());
            }
        }
        Ok(Ok(ack(context.id)))
    }

    async fn set_context_attributes(
        &self,
        _cx: &Call,
        selector: ContextSelector,
        attributes: BTreeMap<String, String>,
    ) -> author::Result<Result<ContextAck, SetContextAttributesError>> {
        let Some(context) = self.find(&selector) else {
            return Ok(Err(SetContextAttributesError::NotFound));
        };
        for candidate in self.contexts.lock().unwrap().iter_mut() {
            if candidate.id == context.id {
                candidate.attributes = attributes.clone();
            }
        }
        Ok(Ok(ack(context.id)))
    }
}

/// The session a fake tab runs. Never the tab's own id, and named after the
/// tab with `-session` appended, so neither is taken for the other.
const fn session_of(tab: Uuid) -> Uuid {
    Uuid::from_u128(tab.as_u128() | 1 << 64)
}

impl contexts_bindings_v1::v1::ContextsBindingsV1 for FakeContexts {
    async fn list_session_bindings(
        &self,
        _cx: &Call,
    ) -> author::Result<Vec<ContextSessionBinding>> {
        Ok(self
            .contexts
            .lock()
            .unwrap()
            .iter()
            .map(|context| ContextSessionBinding {
                context_id: context.id,
                session_id: session_of(context.id),
            })
            .collect())
    }

    async fn selected_for_client(
        &self,
        _cx: &Call,
        _client_id: Uuid,
    ) -> author::Result<Option<Uuid>> {
        Ok(self.selected())
    }
}

impl sessions_state::v1::SessionsState for FakeContexts {
    async fn list_sessions(&self, _cx: &Call) -> author::Result<Vec<SessionSummary>> {
        Ok(self
            .contexts
            .lock()
            .unwrap()
            .iter()
            .map(|context| SessionSummary {
                id: session_of(context.id),
                name: context.name.as_ref().map(|name| format!("{name}-session")),
                client_count: 0,
            })
            .collect())
    }

    async fn get_session(
        &self,
        _cx: &Call,
        _selector: SessionSelector,
    ) -> author::Result<Result<SessionSummary, SessionQueryError>> {
        Ok(Err(SessionQueryError::NotFound))
    }
}

/// Workspaces provider fake: only the default workspace.
struct FakeWorkspaces;

fn default_workspace() -> WorkspaceSummary {
    WorkspaceSummary {
        id: Uuid::nil(),
        name: "default".into(),
        tab_ids: Vec::new(),
        active: true,
    }
}

impl workspaces_state::v1::WorkspacesState for FakeWorkspaces {
    async fn list_workspaces(&self, _cx: &Call) -> author::Result<Vec<WorkspaceSummary>> {
        Ok(vec![default_workspace()])
    }

    async fn get_workspace(
        &self,
        _cx: &Call,
        _selector: WorkspaceSelector,
    ) -> author::Result<Result<WorkspaceSummary, WorkspaceQueryError>> {
        Ok(Ok(default_workspace()))
    }

    async fn current_workspace(&self, _cx: &Call) -> author::Result<Option<WorkspaceSummary>> {
        Ok(Some(default_workspace()))
    }
}

/// Whole sessions fake: one for each tab.
struct FakeWholeSessions(FakeContexts);

const fn whole_of(tab: Uuid) -> Uuid {
    Uuid::from_u128(tab.as_u128() | 1 << 100)
}

impl whole_sessions_state_v1::v1::WholeSessionsStateV1 for FakeWholeSessions {
    async fn list_sessions(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<Vec<whole_sessions_state_v1::SessionSummary>, WorkspaceQueryError>>
    {
        let contexts = self.0.contexts.lock().unwrap();
        let session = |tab: &ContextSummary| whole_sessions_state_v1::SessionSummary {
            id: whole_of(tab.id),
            name: None,
            label: format!("{}-whole", tab.name.as_deref().unwrap_or_default()),
            workspace_ids: Vec::new(),
            tab_ids: vec![tab.id],
            active: false,
        };
        Ok(Ok(contexts.iter().map(session).collect()))
    }
}

/// Clients identity fake: the test's calls come from no client.
struct FakeIdentity;

impl clients_identity::v1::ClientsIdentity for FakeIdentity {
    async fn current_stream_provenance(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<StreamProvenance, IdentityError>> {
        Ok(Ok(StreamProvenance::HostInternal))
    }

    async fn current_principal(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<LocalPrincipal, IdentityError>> {
        Ok(Err(IdentityError::NoCurrentClient))
    }
}

/// The catalog's tab names in order, and the one marked active.
async fn catalog(host: &TestHost) -> author::Result<(Vec<String>, Option<String>)> {
    let tabs = host
        .remote::<tabs_catalog_v1::v1::Client>()
        .list_tabs()
        .await?
        .map_err(author::Error::failed)?;
    let active = tabs
        .iter()
        .find(|tab| tab.active)
        .map(|tab| tab.name.clone());
    Ok((tabs.into_iter().map(|tab| tab.name).collect(), active))
}

async fn contract(mode: Mode) -> author::Result<()> {
    let contexts = FakeContexts::new();
    let host = TestHost::new(mode)
        .fake::<dyn contexts_state::v1::ContextsState, _>(contexts.clone())?
        .fake::<dyn contexts_commands::v1::ContextsCommands, _>(contexts.clone())?
        .fake::<dyn contexts_creation_order_v1::v1::ContextsCreationOrderV1, _>(contexts.clone())?
        .fake::<dyn workspaces_state::v1::WorkspacesState, _>(FakeWorkspaces)?
        .fake::<dyn clients_identity::v1::ClientsIdentity, _>(FakeIdentity)?
        .load(bmux_tabs_plugin::plugin_crate())
        .await?;

    // The catalog lists every live tab in the canonical order (here by
    // creation, nothing persisted yet) and marks the caller's current tab.
    assert_eq!(
        catalog(&host).await?,
        (vec!["alpha".into(), "beta".into()], Some("alpha".into()))
    );
    // Switching selects through the contexts authority. The bundled direct
    // handle (fast path) and the checked codec serve the same provider.
    let commands = host.client::<tabs_commands::v1::Client>();
    let switched: tabs_commands::TabAck = commands
        .switch_tab("beta".into())
        .await?
        .map_err(|error| author::Error::failed(format!("{error:?}")))?;
    assert_eq!(switched.id, Some(BETA.to_string()));
    assert_eq!(contexts.selected(), Some(BETA));
    // A new tab is appended to the persisted order, which a move rewrites;
    // both round-trip through the host's storage.
    let created: tabs_commands::TabAck = host
        .remote::<tabs_commands::v1::Client>()
        .new_tab(Some("gamma".into()))
        .await?
        .map_err(|error| author::Error::failed(format!("{error:?}")))?;
    let gamma = Uuid::parse_str(created.id.as_deref().unwrap_or_default())
        .map_err(|error| author::Error::failed(error.to_string()))?;
    assert_eq!(
        catalog(&host).await?.0,
        ["alpha", "beta", "gamma"],
        "{mode:?}: the new tab follows the tabs it joined"
    );
    let _: tabs_commands::TabAck = commands
        .move_tab(gamma, ALPHA, TabMovePlacement::Before)
        .await?
        .map_err(|error| author::Error::failed(format!("{error:?}")))?;
    assert_eq!(catalog(&host).await?.0, ["gamma", "alpha", "beta"]);
    // Validation answers before any host call.
    assert!(matches!(
        commands
            .focus_pane_in_direction(None, PaneDirection::Horizontal)
            .await?,
        Err(PaneMutationError::InvalidArgument { .. })
    ));
    // Personal views belong to the invoking client's principal; the test's
    // calls have none.
    assert_eq!(
        host.remote::<tabs_personal_views::v1::Client>()
            .list_views()
            .await?,
        Err(PersonalViewError::NoPrincipal)
    );
    // Commands run through the generated handler trait on the instance.
    let refused = host.command("bmux.tabs", "goto-tab", &["0"]).await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.message.contains("tab index must be 1 or greater")),
        "{mode:?}: {refused:?}"
    );
    assert_eq!(host.command("bmux.tabs", "goto-tab", &["2"]).await?, 0);
    assert_eq!(contexts.selected(), Some(ALPHA));

    // The tab list, status and bell snapshots live on the activation's bus
    // in both modes (over plug-rt as a dylib): the plugin registered the
    // retained tab list, which replays to a new serialized subscriber. (The
    // fakes publish no catalog events, so it stays the registered snapshot.)
    let mut tab_list = host.subscribe::<tabs_list::TabListSnapshot>()?;
    let replayed =
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, tab_list.next())
            .await
            .map_err(|_| author::Error::failed(format!("{mode:?}: the tab list did not replay")))?;
    assert!(
        matches!(replayed, Some(Ok(_))),
        "{mode:?}: the tab list replays its retained value: {replayed:?}"
    );
    host.shutdown().await
}

/// Tabs created first and second, whose ids sort the other way.
const FIRST: Uuid = Uuid::from_u128(0xF2);
const SECOND: Uuid = Uuid::from_u128(0xF1);

/// Tabs nobody has ordered yet (for example while the catalog observer is
/// still behind their creations) are walked, listed and persisted in creation
/// order, never id order: `goto-tab 2` selects the tab created second.
async fn creation_order(mode: Mode) -> author::Result<()> {
    let contexts = FakeContexts::with_tabs(&[(FIRST, "first"), (SECOND, "second")]);
    let host = TestHost::new(mode)
        .fake::<dyn contexts_state::v1::ContextsState, _>(contexts.clone())?
        .fake::<dyn contexts_commands::v1::ContextsCommands, _>(contexts.clone())?
        .fake::<dyn contexts_creation_order_v1::v1::ContextsCreationOrderV1, _>(contexts.clone())?
        .fake::<dyn workspaces_state::v1::WorkspacesState, _>(FakeWorkspaces)?
        .fake::<dyn clients_identity::v1::ClientsIdentity, _>(FakeIdentity)?
        .load(bmux_tabs_plugin::plugin_crate())
        .await?;

    assert_eq!(
        catalog(&host).await?,
        (vec!["first".into(), "second".into()], Some("first".into())),
        "{mode:?}: unordered tabs list in creation order"
    );
    assert_eq!(host.command("bmux.tabs", "goto-tab", &["2"]).await?, 0);
    assert_eq!(contexts.selected(), Some(SECOND), "{mode:?}");
    // The first append persists every unordered tab in creation order, the
    // new one last.
    let _: tabs_commands::TabAck = host
        .remote::<tabs_commands::v1::Client>()
        .new_tab(Some("third".into()))
        .await?
        .map_err(|error| author::Error::failed(format!("{error:?}")))?;
    assert_eq!(
        catalog(&host).await?.0,
        ["first", "second", "third"],
        "{mode:?}: the persisted order is creation order"
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn unordered_tabs_follow_creation_order_in_both_modes() {
    both_modes(creation_order).await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn tabs_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}

/// Two tabs with one name: so are their sessions.
const TWIN: Uuid = Uuid::from_u128(0xC3);
const OTHER_TWIN: Uuid = Uuid::from_u128(0xC4);

/// Commands with a session act on that session's tabs only, those with a tab in
/// that tab, and one that names no single one changes nothing.
async fn session_commands(mode: Mode) -> author::Result<()> {
    let contexts = FakeContexts::with_tabs(&[
        (ALPHA, "alpha"),
        (BETA, "beta"),
        (TWIN, "twin"),
        (OTHER_TWIN, "twin"),
    ]);
    let host = TestHost::new(mode)
        .fake::<dyn contexts_state::v1::ContextsState, _>(contexts.clone())?
        .fake::<dyn contexts_commands::v1::ContextsCommands, _>(contexts.clone())?
        .fake::<dyn contexts_creation_order_v1::v1::ContextsCreationOrderV1, _>(contexts.clone())?
        .fake::<dyn contexts_bindings_v1::v1::ContextsBindingsV1, _>(contexts.clone())?
        .fake::<dyn sessions_state::v1::SessionsState, _>(contexts.clone())?
        .fake::<dyn workspaces_state::v1::WorkspacesState, _>(FakeWorkspaces)?
        .fake::<dyn whole_sessions_state_v1::v1::WholeSessionsStateV1, _>(FakeWholeSessions(
            contexts.clone(),
        ))?
        .fake::<dyn clients_identity::v1::ClientsIdentity, _>(FakeIdentity)?
        .load(bmux_tabs_plugin::plugin_crate())
        .await?;
    let ids = || -> Vec<Uuid> {
        let contexts = contexts.contexts.lock().unwrap();
        contexts.iter().map(|context| context.id).collect()
    };
    let all = [ALPHA, BETA, TWIN, OTHER_TWIN];
    let unknown = Uuid::from_u128(7).to_string();
    let tab_commands = [
        &["kill-all-tabs"][..],
        &["kill-tab", "alpha"],
        &["kill-tab", "active"],
        &["switch-tab", "beta"],
        &["new-tab"],
        &["list-tabs"],
    ];
    let pane_commands = [
        &["focus-pane-in-direction", "--direction", "next"][..],
        &["split-pane", "--direction", "vertical"],
        &["resize-pane"],
        &["zoom-pane"],
        &["list-floating-panes"],
        &["close-active-pane"],
        &["restart-pane"],
    ];
    // Unknown, a tab's name or id for a session, ambiguous, empty and missing.
    let alpha = ALPHA.to_string();
    let sessions = [
        &["--session", "nowhere"][..],
        &["--session", &unknown],
        &["--session", "alpha"],
        &["--session", &alpha],
        &["-s", "nowhere"],
        &["--session", ""],
        &["--session"],
    ];
    let tabs = [
        &["--tab", "nowhere"][..],
        &["--tab", &unknown],
        &["--tab", "twin"],
        &["-t", "twin"],
        &["--tab", ""],
        &["--tab"],
    ];
    for (commands, places, what) in [
        (&tab_commands[..], &sessions[..], "session"),
        (&pane_commands, &tabs, "tab"),
    ] {
        for (command, place) in commands
            .iter()
            .flat_map(|command| places.iter().map(move |place| (command, place)))
        {
            let arguments = [&command[1..], place].concat();
            let refused = host.command("bmux.tabs", command[0], &arguments).await;
            assert!(
                refused.as_ref().is_err_and(
                    |error| error.message.contains(what) && !error.message.contains("failed")
                ),
                "{mode:?}: {command:?} {place:?}: {refused:?}"
            );
            assert_eq!(ids(), all, "{mode:?}: {command:?} {place:?}");
            assert_eq!(contexts.selected(), Some(ALPHA));
        }
    }
    // Another session's tab, and `active` for a caller that selected none.
    for arguments in [
        &["beta", "--session", "alpha-whole"][..],
        &[&BETA.to_string(), "--session", "alpha-whole"],
        &["active"],
    ] {
        for command in ["kill-tab", "switch-tab"] {
            host.command("bmux.tabs", command, arguments)
                .await
                .expect_err("no such tab in the session");
            assert_eq!(ids(), all, "{mode:?}: {command} {arguments:?}");
            assert_eq!(contexts.selected(), Some(ALPHA));
        }
    }

    // The session's value is never taken for the target, wherever it stands.
    let switch = ["--session", "beta-whole", "active"];
    assert_eq!(host.command("bmux.tabs", "switch-tab", &switch).await?, 0);
    assert_eq!(contexts.selected(), Some(BETA));
    let kill = ["active", "--session", &whole_of(TWIN).to_string()];
    assert_eq!(host.command("bmux.tabs", "kill-tab", &kill).await?, 0);
    assert_eq!(ids(), [ALPHA, BETA, OTHER_TWIN]);
    let kill = ["--session", "alpha-whole"];
    assert_eq!(host.command("bmux.tabs", "kill-all-tabs", &kill).await?, 0);
    assert_eq!(ids(), [BETA, OTHER_TWIN]);

    // The typed service does the same.
    let service = host.remote::<tabs_session_commands::v1::Client>();
    let named = |name: Option<&str>| Selector {
        id: None,
        name: name.map(Into::into),
        index: None,
    };
    for session in [named(Some("nowhere")), named(None)] {
        service
            .kill_all_tabs(session.clone(), false)
            .await?
            .expect_err("no session");
        service
            .kill_tab(session.clone(), "beta".into(), false)
            .await?
            .expect_err("no session");
        service
            .switch_tab(session.clone(), "beta".into())
            .await?
            .expect_err("no session");
        service
            .new_tab(session, None)
            .await?
            .expect_err("no session");
    }
    assert_eq!(ids(), [BETA, OTHER_TWIN]);
    let listed = host
        .remote::<tabs_state::v1::Client>()
        .list_tabs(Some("beta-session".into()))
        .await?;
    assert_eq!(listed.len(), 1, "{mode:?}: {listed:?}");
    assert_eq!(listed[0].id, BETA.to_string());
    let failed = |error: tabs_commands::TabError| author::Error::failed(format!("{error:?}"));
    service
        .new_tab(named(Some("beta-session")), Some("delta".into()))
        .await?
        .map_err(failed)?;
    service
        .switch_tab(named(Some("delta-session")), "delta".into())
        .await?
        .map_err(failed)?;
    assert_eq!(contexts.selected(), ids().last().copied());
    service
        .kill_tab(named(Some("delta-session")), "active".into(), false)
        .await?
        .map_err(failed)?;
    service
        .kill_all_tabs(named(Some("beta-session")), false)
        .await?
        .map_err(failed)?;
    assert_eq!(ids(), [OTHER_TWIN]);
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_obey_their_session_in_both_modes() {
    both_modes(session_commands).await.unwrap();
}
