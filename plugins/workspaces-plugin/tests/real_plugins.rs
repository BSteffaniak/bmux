//! Closing workspaces and stepping through them with the real workspaces,
//! tabs, contexts and clients plugins.
//!
//! What closes no workspace runs in both packaging modes, as dynamic
//! libraries without the tabs plugin: its library can hang when a host stops
//! right after loading it.
//!
//! Only sessions are faked: selecting one commits the calling client's
//! selection through the clients plugin, as attaching to it does in a
//! server. Tabs therefore calls back into workspaces for a client whose
//! selected tab is the one being moved.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bmux_clients_plugin_api::{clients_selection_commands_v1, clients_selection_state_v1};
use bmux_contexts_plugin_api::{contexts_bindings_v1, contexts_commands};
use bmux_plugin_sdk::author::{self, Call, ServiceClient as _};
use bmux_plugin_sdk::definition::PluginHostServices;
use bmux_plugin_test::{Mode, TestHost};
use bmux_sessions_plugin_api::sessions_commands::{
    self, KillSessionError, NewSessionError, ReconcileError, RenameSessionError,
    SelectSessionError, SessionAck,
};
use bmux_sessions_plugin_api::sessions_state::{
    self, SessionQueryError, SessionSelector, SessionSummary,
};
use bmux_tabs_plugin_api::{tabs_personal_commands, tabs_personal_views};
use bmux_workspaces_plugin_api::whole_sessions_commands_v1 as whole_commands;
use bmux_workspaces_plugin_api::whole_sessions_state_v1::{
    self as whole, SessionSelector as Which,
};
use bmux_workspaces_plugin_api::workspaces_commands::{self, WorkspaceAck, WorkspaceCommandError};
use bmux_workspaces_plugin_api::workspaces_state::{self, WorkspaceSelector};
use switchy_uuid::Uuid;

const PRINCIPAL: Uuid = Uuid::from_u128(0x9);
const OTHER_PRINCIPAL: Uuid = Uuid::from_u128(0x8);
const ALICE: Uuid = Uuid::from_u128(0xA1);
const ALICE_AGAIN: Uuid = Uuid::from_u128(0xA2);
const BOB: Uuid = Uuid::from_u128(0xB1);
const GONE: Uuid = Uuid::from_u128(0xDEAD);

/// Sessions fake. A test acts as one client at a time ([`Self::acting`]).
#[derive(Clone, Default)]
struct Sessions(Arc<Mutex<Option<PluginHostServices>>>);

impl Sessions {
    fn acting(&self, client: PluginHostServices) {
        *self.0.lock().unwrap() = Some(client);
    }

    /// Commit the acting client's selection to `session` and the tab it runs.
    async fn commit(&self, session: Uuid) -> author::Result<()> {
        let host = self.0.lock().unwrap().clone().expect("an acting client");
        let context = contexts_bindings_v1::v1::Client::connect(host.clone())
            .list_session_bindings()
            .await?
            .into_iter()
            .find(|binding| binding.session_id == session)
            .map(|binding| binding.context_id);
        let current = clients_selection_state_v1::v1::Client::connect(host.clone())
            .current()
            .await?;
        let commands = clients_selection_commands_v1::v1::Client::connect(host);
        let reserved = commands.begin(ok(current)?.revision).await?;
        ok(commands
            .commit(ok(reserved)?.revision, context, Some(session))
            .await?)?;
        Ok(())
    }
}

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> author::Result<T> {
    result.map_err(|error| author::Error::failed(format!("{error:?}")))
}

fn io<T>(result: std::io::Result<T>) -> author::Result<T> {
    ok(result)
}

const fn ack(id: Uuid) -> SessionAck {
    SessionAck { id }
}

impl sessions_state::v1::SessionsState for Sessions {
    async fn list_sessions(&self, _cx: &Call) -> author::Result<Vec<SessionSummary>> {
        Ok(Vec::new())
    }

    async fn get_session(
        &self,
        _cx: &Call,
        selector: SessionSelector,
    ) -> author::Result<Result<SessionSummary, SessionQueryError>> {
        Ok(selector
            .id
            .map(|id| SessionSummary {
                id,
                name: None,
                client_count: 0,
            })
            .ok_or(SessionQueryError::NotFound))
    }
}

impl sessions_commands::v1::SessionsCommands for Sessions {
    async fn new_session(
        &self,
        _cx: &Call,
        _name: Option<String>,
    ) -> author::Result<Result<SessionAck, NewSessionError>> {
        Ok(Ok(ack(Uuid::new_v4())))
    }

    async fn kill_session(
        &self,
        _cx: &Call,
        selector: SessionSelector,
        _force_local: bool,
    ) -> author::Result<Result<SessionAck, KillSessionError>> {
        Ok(selector.id.map(ack).ok_or(KillSessionError::NotFound))
    }

    async fn select_session(
        &self,
        _cx: &Call,
        selector: SessionSelector,
    ) -> author::Result<Result<SessionAck, SelectSessionError>> {
        let Some(id) = selector.id else {
            return Ok(Err(SelectSessionError::NotFound));
        };
        self.commit(id).await?;
        Ok(Ok(ack(id)))
    }

    async fn rename_session(
        &self,
        _cx: &Call,
        selector: SessionSelector,
        _name: String,
    ) -> author::Result<Result<SessionAck, RenameSessionError>> {
        Ok(selector.id.map(ack).ok_or(RenameSessionError::NotFound))
    }

    async fn reconcile_client_membership(
        &self,
        _cx: &Call,
        _client_id: Uuid,
        _previous: Option<Uuid>,
        next: Option<Uuid>,
    ) -> author::Result<Result<SessionAck, ReconcileError>> {
        Ok(Ok(ack(next.unwrap_or_else(Uuid::nil))))
    }
}

/// The loaded plugins on one data directory.
struct Fixture {
    host: TestHost,
    sessions: Sessions,
    data: PathBuf,
}

impl Fixture {
    async fn new(mode: Mode, data: &Path) -> author::Result<Self> {
        let sessions = Sessions::default();
        let host = TestHost::in_data_dir(mode, data.to_path_buf())
            .fake::<dyn sessions_state::v1::SessionsState, _>(sessions.clone())?
            .fake::<dyn sessions_commands::v1::SessionsCommands, _>(sessions.clone())?
            .principals(Arc::new(|client| match client {
                ALICE | ALICE_AGAIN => Some(PRINCIPAL),
                BOB => Some(OTHER_PRINCIPAL),
                _ => None,
            }))
            .load(bmux_contexts_plugin::plugin_crate())
            .await?
            .load(bmux_clients_plugin::plugin_crate())
            .await?
            .load(bmux_workspaces_plugin::plugin_crate())
            .await?;
        let host = match mode {
            Mode::Bundled => host.load(bmux_tabs_plugin::plugin_crate()).await?,
            Mode::Dylib => host,
        };
        Ok(Self {
            host,
            sessions,
            data: data.to_path_buf(),
        })
    }

    /// Connect `client` and show it a new tab of the default workspace.
    async fn attach(&self, client: Uuid, principal: Uuid) -> author::Result<Uuid> {
        self.host.connect(client, principal).await?;
        self.tab(client, Uuid::nil()).await
    }

    fn acting(&self, client: Uuid) -> PluginHostServices {
        let services = self.host.services_as_client(client);
        self.sessions.acting(services.clone());
        services
    }

    fn contexts(&self, client: Uuid) -> contexts_commands::v1::Client {
        contexts_commands::v1::Client::connect(self.acting(client))
    }

    fn commands(&self, client: Uuid) -> workspaces_commands::v1::Client {
        workspaces_commands::v1::Client::connect(self.acting(client))
    }

    /// Open a tab in `workspace` and select it for `client`.
    async fn tab(&self, client: Uuid, workspace: Uuid) -> author::Result<Uuid> {
        let attribute = if workspace.is_nil() {
            "default".to_string()
        } else {
            workspace.to_string()
        };
        let attributes = BTreeMap::from([("workspace".to_string(), attribute)]);
        let created = self
            .contexts(client)
            .create_context(None, attributes)
            .await?;
        Ok(ok(created)?.id)
    }

    async fn workspace(&self, client: Uuid, name: &str) -> author::Result<Uuid> {
        let created = self
            .commands(client)
            .new_workspace(Some(name.into()))
            .await?;
        Ok(ok(created)?.id)
    }

    async fn close(
        &self,
        client: Uuid,
        workspace: Uuid,
    ) -> author::Result<Result<WorkspaceAck, WorkspaceCommandError>> {
        self.commands(client)
            .kill_workspace(WorkspaceSelector {
                id: Some(workspace),
                name: None,
            })
            .await
    }

    /// Each workspace's name and number of tabs; the client's own is marked.
    async fn listing(&self, client: Uuid) -> author::Result<Vec<String>> {
        Ok(workspaces_state::v1::Client::connect(self.acting(client))
            .list_workspaces()
            .await?
            .into_iter()
            .map(|workspace| {
                let mark = if workspace.active { "*" } else { "" };
                format!("{mark}{}:{}", workspace.name, workspace.tab_ids.len())
            })
            .collect())
    }

    fn whole(&self, client: Uuid) -> whole_commands::v1::Client {
        whole_commands::v1::Client::connect(self.acting(client))
    }

    async fn sessions(&self, client: Uuid) -> author::Result<Vec<whole::SessionSummary>> {
        ok(whole::v1::Client::connect(self.acting(client))
            .list_sessions()
            .await?)
    }

    /// Each session's name, workspaces and tabs; the client's own is marked.
    async fn session_listing(&self, client: Uuid) -> author::Result<Vec<String>> {
        Ok(self
            .sessions(client)
            .await?
            .into_iter()
            .map(|session| {
                format!(
                    "{}{}:{}:{}",
                    if session.active { "*" } else { "" },
                    session.name.as_deref().unwrap_or("-"),
                    session.workspace_ids.len(),
                    session.tab_ids.len()
                )
            })
            .collect())
    }

    /// The workspace each tab names.
    async fn memberships(&self) -> author::Result<BTreeMap<Uuid, String>> {
        let contexts =
            bmux_contexts_plugin_api::contexts_state::v1::Client::connect(self.host.services())
                .list_contexts()
                .await?;
        Ok(contexts
            .into_iter()
            .map(|mut context| {
                let workspace = context.attributes.remove("workspace").unwrap_or_default();
                (context.id, workspace)
            })
            .collect())
    }

    /// The tabs `client`'s default view shows of `workspace`, which it
    /// arranges first when it has not.
    async fn bar(&self, client: Uuid, workspace: Uuid) -> author::Result<Vec<Uuid>> {
        let views = tabs_personal_views::v1::Client::connect(self.acting(client));
        let commands = tabs_personal_commands::v1::Client::connect(self.acting(client));
        ok(commands.ensure_default(Uuid::new_v4()).await?)?;
        // The plugin arranges what an attachment shows too, so another
        // revision can come first.
        for _ in 0..100 {
            let view = ok(views.default_view().await?)?;
            let arranged = view
                .workspaces
                .into_iter()
                .find(|arrangement| arrangement.workspace_id == workspace);
            if let Some(arranged) = arranged {
                let tabs = arranged.members.into_iter();
                return Ok(tabs.map(|member| member.context_id).collect());
            }
            let _ = commands
                .initialize_workspace(Uuid::new_v4(), view.view_id, view.revision, workspace)
                .await?;
        }
        Err(author::Error::failed("the view never arranged it"))
    }

    fn storage(&self, plugin: &str) -> PathBuf {
        self.data.join("plugin-storage").join(plugin)
    }

    /// Make every write of `plugin` fail until [`Self::unblock`].
    fn block(&self, plugin: &str) -> author::Result<()> {
        let storage = self.storage(plugin);
        let aside = storage.with_extension("aside");
        io(switchy_fs::sync::rename(&storage, &aside))?;
        while let Err(error) = switchy_fs::sync::write(&storage, b"not a directory") {
            Self::saved_meanwhile(&storage, &aside, error)?;
            // Not empty while one is being written.
            let _ = switchy_fs::sync::remove_dir(&storage);
        }
        Ok(())
    }

    fn unblock(&self, plugin: &str) -> author::Result<()> {
        let storage = self.storage(plugin);
        let aside = storage.with_extension("aside");
        io(switchy_fs::sync::remove_file(&storage))?;
        while let Err(error) = switchy_fs::sync::rename(&aside, &storage) {
            Self::saved_meanwhile(&storage, &aside, error)?;
        }
        Ok(())
    }

    /// Move to `aside` what the plugin saved in the background in a `storage` directory it made
    /// again, for which `error` came.
    fn saved_meanwhile(storage: &Path, aside: &Path, error: std::io::Error) -> author::Result<()> {
        if !switchy_fs::exists(storage) {
            return io(Err(error));
        }
        for entry in io(switchy_fs::sync::read_dir_sorted(storage))? {
            // Not one that is still being written.
            if entry.path().extension().is_some_and(|kind| kind == "bin") {
                io(switchy_fs::sync::rename(
                    entry.path(),
                    aside.join(entry.file_name()),
                ))?;
            }
        }
        Ok(())
    }

    /// What the workspaces plugin stored under `key`.
    fn stored(&self, key: &str) -> author::Result<serde_json::Value> {
        stored(&self.data, key)
    }
}

fn stored(data: &Path, key: &str) -> author::Result<serde_json::Value> {
    let path = bmux_plugin::host_storage::path(data, "bmux.workspaces", key);
    ok(serde_json::from_slice(&io(switchy_fs::sync::read(path))?))
}

const HISTORY: &str = "workspaces.navigation_history.v1";
const PRINCIPALS: &str = "workspaces.principal_navigation.v1";
const NOBODY: &str = r#"{"version":1,"active_by_client":{},"previous_by_client":{}}"#;

fn nobody() -> serde_json::Value {
    serde_json::from_str(NOBODY).unwrap()
}

async fn closes_the_current_workspace(data: &Path) -> author::Result<()> {
    let fixture = Fixture::new(Mode::Bundled, data).await?;
    fixture.attach(ALICE, PRINCIPAL).await?;
    let second = fixture.workspace(ALICE, "second").await?;
    fixture.tab(ALICE, second).await?;
    assert_eq!(fixture.listing(ALICE).await?, ["default:1", "*second:2"]);

    ok(fixture.close(ALICE, second).await?)?;
    assert_eq!(fixture.listing(ALICE).await?, ["*default:3"]);
    // Saved too: there is nothing for a restart to bring back.
    let catalog = fixture.stored("workspaces.catalog")?;
    assert_eq!(catalog.as_array().map(Vec::len), Some(1));
    // Nowhere else to go back to.
    assert_eq!(
        fixture.commands(ALICE).last_workspace().await?,
        Err(WorkspaceCommandError::NoPreviousWorkspace)
    );

    // The only workspace leaves a fresh default one behind.
    ok(fixture.close(ALICE, Uuid::nil()).await?)?;
    assert_eq!(fixture.listing(ALICE).await?, ["*default:3"]);
    assert_ne!(
        fixture.stored("workspaces.catalog")?[0]["id"],
        serde_json::json!(Uuid::nil())
    );
    fixture.host.shutdown().await
}

async fn closes_the_default_workspace(data: &Path) -> author::Result<()> {
    let fixture = Fixture::new(Mode::Bundled, data).await?;
    fixture.attach(ALICE, PRINCIPAL).await?;
    fixture.workspace(ALICE, "second").await?;
    ok(fixture.close(ALICE, Uuid::nil()).await?)?;
    assert_eq!(fixture.listing(ALICE).await?, ["*second:2"]);

    // A client that selected nothing yet can list too.
    fixture.host.connect(BOB, OTHER_PRINCIPAL).await?;
    assert_eq!(fixture.listing(BOB).await?, ["*second:2"]);
    // A new session's tab names the default workspace, closed or not.
    let tab = fixture.tab(BOB, Uuid::nil()).await?;
    assert_eq!(fixture.listing(BOB).await?, ["*second:3"]);
    // Tabs places it in the open one, so every reader finds it there.
    wait_for(async || Ok(fixture.memberships().await?[&tab] != "default")).await?;
    fixture.host.shutdown().await
}

/// A restored tab can name a workspace that was closed, and nothing announces
/// it. The tabs plugin places it when it next publishes its tabs.
async fn places_a_tab_that_names_a_closed_workspace(data: &Path) -> author::Result<()> {
    let fixture = Fixture::new(Mode::Bundled, data).await?;
    let tab = fixture.attach(ALICE, PRINCIPAL).await?;
    let selector = bmux_contexts_plugin_api::contexts_state::ContextSelector {
        id: Some(tab),
        name: None,
    };
    let closed = BTreeMap::from([("workspace".to_string(), GONE.to_string())]);
    ok(fixture
        .contexts(ALICE)
        .set_context_attributes(selector.clone(), closed)
        .await?)?;
    assert_eq!(fixture.listing(ALICE).await?, ["*default:1"]);

    ok(fixture
        .contexts(ALICE)
        .rename_context(selector, "restored".into())
        .await?)?;
    wait_for(async || Ok(fixture.memberships().await?[&tab] != GONE.to_string())).await?;
    assert_eq!(fixture.listing(ALICE).await?, ["*default:1"]);
    fixture.host.shutdown().await
}

/// The tabs of a closed workspace show in the bar of those who already use
/// the one they go to.
async fn shows_the_tabs_of_a_closed_workspace(data: &Path) -> author::Result<()> {
    let fixture = Fixture::new(Mode::Bundled, data).await?;
    let first = fixture.attach(ALICE, PRINCIPAL).await?;
    assert_eq!(fixture.bar(ALICE, Uuid::nil()).await?, [first]);
    let second = fixture.workspace(ALICE, "second").await?;
    let moving = fixture.bar(ALICE, second).await?;
    assert_eq!(moving.len(), 1);

    ok(fixture.close(ALICE, second).await?)?;
    assert_eq!(fixture.bar(ALICE, Uuid::nil()).await?, [first, moving[0]]);
    fixture.host.shutdown().await
}

/// Wait for what a plugin does in the background.
async fn wait_for(done: impl AsyncFn() -> author::Result<bool>) -> author::Result<()> {
    // A hang guard, never a budget.
    let deadline = std::time::Instant::now() + std::time::Duration::from_mins(2);
    while !done().await? {
        if std::time::Instant::now() > deadline {
            return Err(author::Error::failed("the plugin never did it"));
        }
        switchy_async::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Ok(())
}

async fn closes_a_workspace_another_client_is_in(data: &Path) -> author::Result<()> {
    let fixture = Fixture::new(Mode::Bundled, data).await?;
    fixture.attach(ALICE, PRINCIPAL).await?;
    fixture.attach(BOB, OTHER_PRINCIPAL).await?;
    let second = fixture.workspace(BOB, "second").await?;
    fixture.workspace(BOB, "third").await?;
    ok(fixture.commands(BOB).prev_workspace().await?)?;
    assert_eq!(
        fixture.listing(BOB).await?,
        ["default:2", "*second:1", "third:1"]
    );

    ok(fixture.close(ALICE, second).await?)?;
    assert_eq!(fixture.listing(ALICE).await?, ["*default:3", "third:1"]);
    assert_eq!(fixture.listing(BOB).await?, ["*default:3", "third:1"]);
    ok(fixture.commands(BOB).last_workspace().await?)?;
    assert_eq!(fixture.listing(BOB).await?, ["default:3", "*third:1"]);
    fixture.host.shutdown().await
}

async fn a_failed_close_can_be_tried_again(data: &Path) -> author::Result<()> {
    let fixture = Fixture::new(Mode::Bundled, data).await?;
    fixture.attach(ALICE, PRINCIPAL).await?;
    let second = fixture.workspace(ALICE, "second").await?;
    fixture.tab(ALICE, second).await?;

    // The tabs plugin cannot move a tab: nothing changed.
    fixture.block("bmux.tabs")?;
    assert!(fixture.close(ALICE, second).await?.is_err());
    assert_eq!(fixture.listing(ALICE).await?, ["default:1", "*second:2"]);
    fixture.unblock("bmux.tabs")?;

    // The tabs moved, but the catalog cannot be saved: the workspace stays.
    fixture.block("bmux.workspaces")?;
    assert!(fixture.close(ALICE, second).await?.is_err());
    assert_eq!(fixture.listing(ALICE).await?, ["*default:3", "second:0"]);
    fixture.unblock("bmux.workspaces")?;

    ok(fixture.close(ALICE, second).await?)?;
    assert_eq!(fixture.listing(ALICE).await?, ["*default:3"]);
    fixture.host.shutdown().await
}

async fn a_reattached_client_steps_from_where_it_is(mode: Mode, data: &Path) -> author::Result<()> {
    let fixture = Fixture::new(mode, data).await?;
    fixture.attach(ALICE, PRINCIPAL).await?;
    let second = fixture.workspace(ALICE, "second").await?;
    fixture.workspace(ALICE, "third").await?;
    ok(fixture.commands(ALICE).prev_workspace().await?)?;
    fixture.host.disconnect(ALICE).await?;

    // The new attachment shows a tab of the second workspace. It came from
    // the third.
    fixture.host.connect(ALICE_AGAIN, PRINCIPAL).await?;
    fixture.tab(ALICE_AGAIN, second).await?;
    let at = async |expected: [&str; 3]| -> author::Result<()> {
        assert_eq!(fixture.listing(ALICE_AGAIN).await?, expected);
        Ok(())
    };
    at(["default:1", "*second:2", "third:1"]).await?;
    ok(fixture.commands(ALICE_AGAIN).last_workspace().await?)?;
    at(["default:1", "second:2", "*third:1"]).await?;
    ok(fixture.commands(ALICE_AGAIN).last_workspace().await?)?;
    at(["default:1", "*second:2", "third:1"]).await?;
    fixture.host.disconnect(ALICE_AGAIN).await?;

    fixture.host.connect(ALICE, PRINCIPAL).await?;
    fixture.tab(ALICE, second).await?;
    ok(fixture.commands(ALICE).next_workspace().await?)?;
    assert_eq!(
        fixture.listing(ALICE).await?,
        ["default:1", "second:3", "*third:1"]
    );
    fixture.host.disconnect(ALICE).await?;

    fixture.host.connect(ALICE_AGAIN, PRINCIPAL).await?;
    fixture.tab(ALICE_AGAIN, second).await?;
    ok(fixture.commands(ALICE_AGAIN).prev_workspace().await?)?;
    at(["*default:1", "second:4", "third:1"]).await?;

    // Another person's attachment inherits nothing.
    fixture.host.connect(BOB, OTHER_PRINCIPAL).await?;
    fixture.tab(BOB, second).await?;
    assert_eq!(
        fixture.commands(BOB).last_workspace().await?,
        Err(WorkspaceCommandError::NoPreviousWorkspace)
    );

    // No client is left, and none is left in the file.
    for client in [ALICE_AGAIN, BOB] {
        fixture.host.disconnect(client).await?;
    }
    let left = serde_json::json!({ "active": Uuid::nil(), "previous": second });
    wait_for(async || {
        Ok(fixture.stored(HISTORY)? == nobody()
            && fixture
                .stored(PRINCIPALS)
                .is_ok_and(|stored| stored["by_principal"][PRINCIPAL.to_string()] == left))
    })
    .await?;
    fixture.host.shutdown().await?;

    // The person's own history outlives the server.
    let fixture = Fixture::new(mode, data).await?;
    fixture.host.connect(ALICE, PRINCIPAL).await?;
    fixture.tab(ALICE, Uuid::nil()).await?;
    ok(fixture.commands(ALICE).last_workspace().await?)?;
    assert_eq!(
        fixture.listing(ALICE).await?,
        ["default:1", "*second:1", "third:0"]
    );
    fixture.host.shutdown().await
}

async fn old_files_lose_clients_that_are_gone(mode: Mode, data: &Path) -> author::Result<()> {
    let path = bmux_plugin::host_storage::path(data, "bmux.workspaces", HISTORY);
    io(switchy_fs::sync::create_dir_all(path.parent().unwrap()))?;
    let old = serde_json::json!({
        "version": 1,
        "active_by_client": { GONE.to_string(): Uuid::nil() },
        "previous_by_client": { GONE.to_string(): Uuid::nil() },
    });
    io(switchy_fs::sync::write(&path, old.to_string()))?;
    let fixture = Fixture::new(mode, data).await?;
    assert_eq!(fixture.stored(HISTORY)?, nobody());
    fixture.host.shutdown().await
}

fn named(name: &str) -> Which {
    Which {
        id: None,
        name: Some(name.into()),
    }
}

const fn main_session() -> Which {
    Which {
        id: Some(Uuid::nil()),
        name: None,
    }
}

async fn sessions_keep_their_workspaces_apart(mode: Mode, data: &Path) -> author::Result<()> {
    let fixture = Fixture::new(mode, data).await?;
    fixture.attach(ALICE, PRINCIPAL).await?;
    fixture.attach(BOB, OTHER_PRINCIPAL).await?;
    assert_eq!(fixture.session_listing(ALICE).await?, ["*-:1:2"]);

    ok(fixture
        .whole(ALICE)
        .new_session(Some("side".into()))
        .await?)?;
    assert_eq!(
        fixture.session_listing(ALICE).await?,
        ["-:1:2", "*side:1:1"]
    );
    assert_eq!(fixture.session_listing(BOB).await?, ["*-:1:2", "side:1:1"]);
    assert_eq!(fixture.listing(ALICE).await?, ["default:2", "*side:1"]);

    // A new workspace joins the session its maker is in.
    fixture.workspace(ALICE, "tests").await?;
    fixture.workspace(BOB, "mail").await?;
    assert_eq!(
        fixture.session_listing(ALICE).await?,
        ["-:2:3", "*side:2:2"]
    );

    // Steps stay inside it.
    for expected in ["side", "tests", "side"] {
        ok(fixture.commands(ALICE).next_workspace().await?)?;
        let listing = fixture.listing(ALICE).await?;
        assert!(listing.contains(&format!("*{expected}:1")), "{listing:?}");
    }

    // Going to a session is going to the tab used last in it.
    let went = ok(fixture.whole(ALICE).switch_session(main_session()).await?)?;
    assert_eq!(fixture.listing(ALICE).await?[3], "*mail:1");
    assert!(went.selected_context_id.is_some());
    let back = ok(fixture.whole(ALICE).switch_session(named("side")).await?)?;
    assert_eq!(fixture.listing(ALICE).await?[1], "*side:1");
    assert!(back.selected_context_id.is_some());

    // Names are one session's only.
    let taken = fixture
        .whole(ALICE)
        .new_session(Some("side".into()))
        .await?;
    assert!(matches!(
        taken,
        Err(WorkspaceCommandError::InvalidName { .. })
    ));
    ok(fixture
        .whole(ALICE)
        .rename_session(main_session(), "home".into())
        .await?)?;
    assert_eq!(
        fixture.session_listing(ALICE).await?,
        ["home:2:3", "*side:2:2"]
    );
    fixture.host.shutdown().await?;

    // They are there again with the next server.
    let fixture = Fixture::new(mode, data).await?;
    let sessions = fixture.sessions(ALICE).await;
    let names: Vec<_> = sessions?
        .into_iter()
        .map(|session| (session.name, session.workspace_ids.len()))
        .collect();
    let expected = [("home", 2), ("side", 2)];
    assert_eq!(
        names,
        expected.map(|(name, count)| (Some(name.into()), count))
    );
    fixture.host.shutdown().await
}

async fn closing_a_session_ends_only_its_tabs(mode: Mode, data: &Path) -> author::Result<()> {
    let fixture = Fixture::new(mode, data).await?;
    fixture.attach(ALICE, PRINCIPAL).await?;
    ok(fixture
        .whole(ALICE)
        .new_session(Some("side".into()))
        .await?)?;
    fixture.workspace(ALICE, "tests").await?;

    // From inside: its client goes to another one first.
    let went = ok(fixture
        .whole(ALICE)
        .kill_session(named("side"), false)
        .await?)?;
    assert!(went.selected_context_id.is_some());
    assert_eq!(fixture.session_listing(ALICE).await?, ["*-:1:1"]);
    assert_eq!(fixture.listing(ALICE).await?, ["*default:1"]);

    // The last one leaves an empty one.
    ok(fixture
        .whole(ALICE)
        .kill_session(main_session(), false)
        .await?)?;
    assert_eq!(fixture.session_listing(ALICE).await?, ["*-:1:0"]);
    fixture.host.shutdown().await
}

async fn tabs_of_a_closed_workspace_stay_in_its_session(data: &Path) -> author::Result<()> {
    let fixture = Fixture::new(Mode::Bundled, data).await?;
    fixture.attach(ALICE, PRINCIPAL).await?;
    let made = ok(fixture
        .whole(ALICE)
        .new_session(Some("side".into()))
        .await?)?;
    let first = made.workspace_id.expect("its workspace");
    fixture.workspace(ALICE, "tests").await?;

    ok(fixture.close(ALICE, first).await?)?;
    assert_eq!(
        fixture.session_listing(ALICE).await?,
        ["-:1:1", "*side:1:2"]
    );

    // Its only one leaves another, as there are tabs to keep.
    let tests = fixture.sessions(ALICE).await?[1].workspace_ids[0];
    ok(fixture.close(ALICE, tests).await?)?;
    assert_eq!(
        fixture.session_listing(ALICE).await?,
        ["-:1:1", "*side:1:2"]
    );

    // Without a tab, the session ends with it.
    let only = fixture.sessions(ALICE).await?[1].clone();
    for tab in only.tab_ids {
        let which = bmux_contexts_plugin_api::contexts_state::ContextSelector {
            id: Some(tab),
            name: None,
        };
        ok(fixture.contexts(ALICE).close_context(which, true).await?)?;
    }
    ok(fixture.close(ALICE, only.workspace_ids[0]).await?)?;
    assert_eq!(fixture.session_listing(ALICE).await?, ["*-:1:1"]);
    fixture.host.shutdown().await
}

/// Run `scenario` on a data directory of its own.
async fn run<F: Future<Output = author::Result<()>>>(scenario: impl FnOnce(PathBuf) -> F) {
    bmux_plugin_test::clock_in_milliseconds();
    let dir = switchy_fs::tempdir().unwrap();
    scenario(dir.path().to_path_buf()).await.unwrap();
}

macro_rules! scenarios {
    ($($name:ident => $scenario:ident($($mode:expr)?);)*) => {$(
        #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
        async fn $name() {
            run(async |data| $scenario($($mode,)? &data).await).await;
        }
    )*};
}

scenarios! {
    close_current => closes_the_current_workspace();
    close_default => closes_the_default_workspace();
    close_viewed => closes_a_workspace_another_client_is_in();
    close_in_view => shows_the_tabs_of_a_closed_workspace();
    restored_tab => places_a_tab_that_names_a_closed_workspace();
    sessions_bundled => sessions_keep_their_workspaces_apart(Mode::Bundled);
    close_session_bundled => closing_a_session_ends_only_its_tabs(Mode::Bundled);
    close_in_session => tabs_of_a_closed_workspace_stay_in_its_session();
    close_retry => a_failed_close_can_be_tried_again();
    reattach_bundled => a_reattached_client_steps_from_where_it_is(Mode::Bundled);
    old_files_bundled => old_files_lose_clients_that_are_gone(Mode::Bundled);
}

// Not in simulator builds: a dynamic library is a real build, with the real clock and tasks.
#[cfg(not(feature = "simulator"))]
scenarios! {
    sessions_dylib => sessions_keep_their_workspaces_apart(Mode::Dylib);
    close_session_dylib => closing_a_session_ends_only_its_tabs(Mode::Dylib);
    reattach_dylib => a_reattached_client_steps_from_where_it_is(Mode::Dylib);
    old_files_dylib => old_files_lose_clients_that_are_gone(Mode::Dylib);
}
