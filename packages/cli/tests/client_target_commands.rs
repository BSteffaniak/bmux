//! `bmux detach` and the tab navigation commands, run in a shell, act on an
//! attached terminal of the person who runs them: with none, one and two real
//! native attach views of one principal, beside one of another principal that
//! no command may touch.
#![cfg(all(unix, feature = "bundled-plugin-windows"))]

#[allow(dead_code)] // Shared process/path fixture supports other integration targets too.
mod support;

use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};

use bmux_cli::attach::{
    NativeAttachEvent, NativeAttachHandle, NativeAttachHost, initialize_native_runtime_state,
    run_native_with_client,
};
use bmux_client::BmuxClient;
use bmux_clients_plugin_api::{clients_presence_state_v1, clients_state};
use bmux_config::{BmuxConfig, ConfigLoadOverrides, ConfigPaths};
use bmux_contexts_plugin_api::{contexts_commands, contexts_state};
use bmux_error::{Context as _, Result, ensure};
use bmux_frontend_runtime::input::{
    InputEvent, KeyEvent, KeyLocation, KeyPhase, LogicalKey, Modifiers, PhysicalKey,
};
use bmux_pane_runtime_plugin_api::pane_runtime_state;
use bmux_pane_runtime_plugin_client::BmuxPaneRuntimeClientExt as _;
use switchy_async::sync::Notify;
use switchy_uuid::Uuid;

/// Every command, with its other arguments.
const COMMANDS: [&[&str]; 10] = [
    &["next-tab"],
    &["prev-tab"],
    &["last-tab"],
    &["goto-tab", "2"],
    &["switch-tab", "beta"],
    &["switch-tab", "active"],
    &["close-current-tab"],
    &["break-pane"],
    &["join-pane", "beta"],
    &["detach"],
];

const NONE: &str = "no attached terminal of yours";
const SEVERAL: &str = "several attached terminals of yours";
const THEIRS: &str = "shown by a client of another identity";
const NOT_YOURS: &str = "is not an attached client of yours";

struct Fixture {
    server: support::ServerEnv,
    control: BmuxClient,
}

impl Fixture {
    async fn start() -> Result<Self> {
        let mut server = support::ServerEnv::new("client-target-commands");
        // Each pane's program says which pane it was told it runs in.
        let program = server.root().join("program");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nprintf %s \"$BMUX_PANE_ID\" > '{}'/pane-of-$$\nwhile read -r line; do :; done\n",
                server.root().display()
            ),
        )?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
        server.write_config(&format!(
            "[general]\ndefault_shell = {}\n[behavior]\nrestore_last_layout = false\npane_shell_integration = false\n[multi_client]\ndefault_follow_mode = false\n",
            serde_json::to_string(&program.to_string_lossy())?,
        ));
        server.start();
        let control = connect_as(&server, Uuid::new_v4()).await?;
        Ok(Self { server, control })
    }

    fn paths(&self) -> ConfigPaths {
        ConfigPaths::new(
            self.server.config_dir.clone(),
            self.server.runtime_dir.clone(),
            self.server.data_dir.clone(),
            self.server.state_dir.clone(),
        )
    }

    /// Run `args` as a shell in `pane` does; whether it succeeded, and what it
    /// said.
    async fn run(&self, pane: Option<Uuid>, args: &[&str]) -> Result<(bool, String)> {
        let mut command = self.server.command(args);
        if let Some(pane) = pane {
            command.env("BMUX_PANE_ID", pane.to_string());
        }
        // The attachments run on this runtime, so waiting must not block it.
        let output = switchy_async::task::spawn_blocking(move || command.output()).await??;
        Ok((output.status.success(), support::combined_output(&output)))
    }

    async fn ok(&self, pane: Option<Uuid>, args: &[&str]) -> Result<String> {
        let (accepted, said) = self.run(pane, args).await?;
        ensure!(accepted, "{args:?} from {pane:?} failed: {said}");
        Ok(said)
    }

    /// Every command with `options` is refused for `reason`, and no tab is
    /// closed.
    async fn all_refused(
        &mut self,
        pane: Option<Uuid>,
        options: &[&str],
        reason: &str,
    ) -> Result<()> {
        let tabs = self.tabs().await?;
        for command in COMMANDS.iter().chain([&&["detach", "--others"][..]]) {
            let args = [command, options].concat();
            let (accepted, said) = self.run(pane, &args).await?;
            ensure!(
                !accepted && said.contains(reason),
                "{args:?} from {pane:?} was not refused as {reason:?}: {said}"
            );
        }
        ensure!(self.tabs().await? == tabs, "a refused command changed tabs");
        Ok(())
    }

    /// Open a floating pane of `scope` in `session`; its id.
    async fn float(&self, session: Uuid, scope: &str) -> Result<Uuid> {
        let session = session.to_string();
        let args = [
            "create-floating-pane",
            "--session",
            &session,
            "--scope",
            scope,
        ];
        let said = self.ok(None, &args).await?;
        let (_, id) = said
            .split_once("created floating pane: ")
            .context("no pane id")?;
        let id = id.split_whitespace().next().context("no pane id")?;
        Ok(id.parse()?)
    }

    async fn create_tab(&mut self, name: &str) -> Result<Uuid> {
        contexts_commands::client::create_context(
            &mut self.control,
            Some(name.to_owned()),
            std::collections::BTreeMap::new(),
        )
        .await?
        .map_err(|error| bmux_error::err!("create tab {name}: {error:?}"))?
        .session_id
        .context("a tab without a session")
    }

    /// Until the server knows that `view` has focus, or has not; the others keep theirs.
    async fn hears_focus(&mut self, view: &View, focused: bool) -> Result<()> {
        let until = Instant::now() + support::HANG_GUARD;
        loop {
            let present =
                clients_presence_state_v1::client::list_presence(&mut self.control).await?;
            let as_told = present.iter().all(|client| {
                client.terminal_focused == (focused || client.client_id.to_string() != view.id)
            });
            if as_told && present.len() > 1 {
                return Ok(());
            }
            ensure!(
                Instant::now() < until,
                "view {} is not known to have focus {focused}: {present:?}",
                view.name
            );
            switchy_async::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn tabs(&mut self) -> Result<Vec<String>> {
        let mut names: Vec<_> = contexts_state::client::list_contexts(&mut self.control)
            .await?
            .into_iter()
            .filter_map(|tab| tab.name)
            .collect();
        names.sort();
        Ok(names)
    }

    /// The session every pane is in.
    async fn sessions(&mut self) -> Result<std::collections::BTreeMap<Uuid, Uuid>> {
        let listed = pane_runtime_state::client::list_pane_processes(&mut self.control)
            .await?
            .map_err(|error| bmux_error::err!("pane processes: {error:?}"))?;
        let panes = listed.panes.into_iter();
        Ok(panes.map(|pane| (pane.pane_id, pane.session_id)).collect())
    }

    /// A new pane beside the active one of `session`.
    async fn split(&mut self, session: Uuid) -> Result<Uuid> {
        let before = self.sessions().await?;
        let id = session.to_string();
        let split = ["split-pane", "--direction", "vertical", "--session", &id];
        self.ok(None, &split).await?;
        let mut after = self.sessions().await?;
        after.retain(|pane, _| !before.contains_key(pane));
        let new = after.into_keys().next();
        new.context("no new pane")
    }

    /// The pane of `session`, which must have been told its own id.
    async fn pane(&mut self, session: Uuid) -> Result<Uuid> {
        let until = Instant::now() + support::HANG_GUARD;
        loop {
            let listed = pane_runtime_state::client::list_pane_processes(&mut self.control)
                .await?
                .map_err(|error| bmux_error::err!("pane processes: {error:?}"))?;
            let pane = listed
                .panes
                .into_iter()
                .find(|pane| pane.session_id == session)
                .context("no pane")?;
            let told = pane.pid.and_then(|pid| {
                std::fs::read_to_string(self.server.root().join(format!("pane-of-{pid}"))).ok()
            });
            if let Some(told) = told.filter(|told| !told.is_empty()) {
                ensure!(told == pane.pane_id.to_string(), "told {told}, is {pane:?}");
                return Ok(pane.pane_id);
            }
            ensure!(Instant::now() < until, "{pane:?} never said its id");
            switchy_async::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn connect_as(server: &support::ServerEnv, principal: Uuid) -> Result<BmuxClient> {
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(server.runtime_dir.join("server.sock"));
    let mut client = BmuxClient::connect_with_principal(
        &endpoint,
        support::HANG_GUARD,
        "client-target-commands",
        principal,
    )
    .await?;
    client.require_service_contracts()?;
    Ok(client)
}

/// One native attach view, which attaches once `start` is notified.
struct View {
    name: &'static str,
    id: String,
    handle: NativeAttachHandle,
    start: Notify,
}

impl View {
    async fn new(
        fixture: &Fixture,
        name: &'static str,
        principal: Uuid,
    ) -> Result<(Self, BmuxClient, NativeAttachHost)> {
        let mut client = connect_as(&fixture.server, principal).await?;
        let id = clients_state::client::current_client(&mut client)
            .await?
            .map_err(|error| bmux_error::err!("current client: {error:?}"))?
            .id
            .to_string();
        let (handle, mut host) = NativeAttachHost::channel(100, 24, 1, |_delivery| Ok(()))?;
        host.set_config_paths(fixture.paths());
        let view = Self {
            name,
            id,
            handle,
            start: Notify::new(),
        };
        Ok((view, client, host))
    }

    /// The session this view presents, from its committed compositor.
    fn session(&self) -> Option<Uuid> {
        self.handle
            .pane_zoom_target(None)
            .map(|target| target.identity.attached_id)
    }

    async fn shows(&self, session: Uuid) -> Result<()> {
        let until = Instant::now() + support::HANG_GUARD;
        while self.session() != Some(session) {
            ensure!(
                Instant::now() < until,
                "view {} shows {:?}, not {session}",
                self.name,
                self.session()
            );
            switchy_async::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    fn focus(&self, focused: bool) -> Result<()> {
        let event = NativeAttachEvent::Input(InputEvent::Focus(focused));
        self.handle.try_send(event)?;
        Ok(())
    }

    /// `ctrl+s`: the default `next-tab` binding.
    fn press_next_tab(&self) -> Result<()> {
        self.handle
            .try_send(NativeAttachEvent::Input(InputEvent::Key(KeyEvent {
                physical: PhysicalKey::Unidentified,
                location: KeyLocation::Standard,
                unmodified: None,
                logical: LogicalKey::Character("s".to_owned()),
                phase: KeyPhase::Press,
                modifiers: Modifiers {
                    control: true,
                    ..Modifiers::default()
                },
                text: None,
            })))?;
        Ok(())
    }
}

#[allow(clippy::too_many_lines)] // One ordered scenario over the same attachments.
async fn exercise(runtime: bmux_cli::runtime_owner::RuntimeOwner) -> Result<()> {
    let mut fixture = Fixture::start().await?;
    let paths = fixture.paths();
    let config = BmuxConfig::load_isolated_with_paths_and_overrides(
        &paths,
        &ConfigLoadOverrides::default(),
    )?;
    initialize_native_runtime_state(&config, &paths, &runtime)?;
    let alpha = fixture.create_tab("alpha").await?;
    let beta = fixture.create_tab("beta").await?;
    let gamma = fixture.create_tab("gamma").await?;
    let alpha_pane = fixture.pane(alpha).await?;
    let gamma_pane = fixture.pane(gamma).await?;
    // The profile's own principal is that of its command lines.
    let me = Uuid::parse_str(std::fs::read_to_string(paths.principal_id_file())?.trim())?;
    let (a, client_a, host_a) = View::new(&fixture, "a", me).await?;
    let (c, client_c, host_c) = View::new(&fixture, "c", me).await?;
    let (kiosk, mut client_k, host_k) = View::new(&fixture, "kiosk", me).await?;
    client_k.set_attach_policy(false).await?;
    client_k.restrict_client(false, true).await?;
    let (theirs, client_b, host_b) = View::new(&fixture, "theirs", Uuid::new_v4()).await?;

    let scenario = async {
        // None of mine: not another principal's, not one that is connected
        // without being attached.
        theirs.start.notify_one();
        theirs.shows(alpha).await?;
        for (pane, reason) in [
            (None, NONE),
            (Some(gamma_pane), NONE),
            (Some(alpha_pane), THEIRS),
        ] {
            fixture.all_refused(pane, &[], reason).await?;
        }
        for id in [&theirs.id, &a.id] {
            let options = ["--client", id];
            fixture.all_refused(None, &options, NOT_YOURS).await?;
        }
        let options = ["--client", "nobody"];
        fixture
            .all_refused(None, &options, "must be a UUID")
            .await?;
        ensure!(theirs.session() == Some(alpha), "their view moved");

        // One of mine, which every command finds, also from a pane nobody
        // shows or that this server does not have.
        a.start.notify_one();
        a.shows(alpha).await?;
        for (pane, command, shown) in [
            (None, &["next-tab"][..], beta),
            (Some(gamma_pane), &["next-tab"], gamma),
            (Some(Uuid::new_v4()), &["prev-tab"], beta),
            (None, &["last-tab"], gamma),
            (None, &["goto-tab", "1"], alpha),
            (None, &["switch-tab", "gamma"], gamma),
            (None, &["switch-tab", "active", "--session", "beta"], beta),
        ] {
            fixture.ok(pane, command).await?;
            a.shows(shown).await?;
        }
        // A pane that only someone else looks at does not mean mine.
        fixture.all_refused(Some(alpha_pane), &[], THEIRS).await?;
        ensure!(a.session() == Some(beta), "a refused command moved a view");
        let said = fixture.ok(None, &["detach", "--others"]).await?;
        ensure!(said.contains("no other attached clients"), "{said}");
        // It closes the tab that view shows. The server used another last.
        contexts_commands::client::select_context(
            &mut fixture.control,
            contexts_state::ContextSelector {
                id: None,
                name: Some("alpha".to_owned()),
            },
        )
        .await?
        .map_err(|error| bmux_error::err!("select alpha: {error:?}"))?;
        fixture.ok(None, &["close-current-tab"]).await?;
        ensure!(fixture.tabs().await? == ["alpha", "gamma"], "wrong tab");
        a.shows(gamma).await?;

        // The shell of a pane moves that pane, whichever is active, and the
        // view goes along, also out of the tab that closes behind it.
        let moved = fixture.split(gamma).await?;
        fixture
            .ok(
                Some(gamma_pane),
                &[
                    "focus-pane-in-direction",
                    "--direction",
                    "left",
                    "--session",
                    "gamma",
                ],
            )
            .await?;
        fixture
            .ok(Some(moved), &["break-pane", "--name", "own"])
            .await?;
        let own = fixture.sessions().await?[&moved];
        ensure!(own != gamma, "the pane did not move");
        a.shows(own).await?;
        ensure!(fixture.tabs().await? == ["alpha", "gamma", "own"], "no tab");
        fixture.ok(Some(moved), &["join-pane", "prev"]).await?;
        a.shows(gamma).await?;
        ensure!(fixture.sessions().await?[&moved] == gamma, "not joined");
        ensure!(fixture.tabs().await? == ["alpha", "gamma"], "tab is left");
        // Alone, it leaves the view where it is; that view brings it back.
        fixture
            .ok(Some(moved), &["break-pane", "--stay", "--name", "own"])
            .await?;
        let own = fixture.sessions().await?[&moved];
        ensure!(own != gamma && a.session() == Some(gamma), "not alone");
        let id = moved.to_string();
        // One that cannot be moved leaves the view where it was, too.
        let refused = ["join-pane", "own", "--beside", &id, "--session", "own"];
        let (accepted, said) = fixture.run(None, &refused).await?;
        ensure!(!accepted && said.contains("already"), "{said}");
        a.shows(gamma).await?;
        fixture
            .ok(None, &["join-pane", "active", "--pane-id", &id])
            .await?;
        ensure!(fixture.sessions().await?[&moved] == gamma, "not back");
        ensure!(fixture.tabs().await? == ["alpha", "gamma"], "tab is left");
        a.shows(gamma).await?;

        // Two of mine: the one that shows the pane, or the one named.
        c.start.notify_one();
        c.shows(alpha).await?;
        for pane in [None, Some(Uuid::new_v4())] {
            fixture.all_refused(pane, &[], SEVERAL).await?;
        }
        let options = ["--client", &theirs.id];
        fixture
            .all_refused(Some(alpha_pane), &options, NOT_YOURS)
            .await?;
        ensure!(
            a.session() == Some(gamma) && c.session() == Some(alpha),
            "wrong view"
        );
        // Both see a pane of every session, wherever it runs; and that a client
        // left in alpha is of the next one to come there, which is `a`.
        let of_all = fixture.float(alpha, "server").await?;
        fixture.all_refused(Some(of_all), &[], SEVERAL).await?;
        let of_a = fixture.float(alpha, "client").await?;
        fixture.ok(Some(gamma_pane), &["prev-tab"]).await?;
        a.shows(alpha).await?;
        // Both show it now.
        fixture.all_refused(Some(alpha_pane), &[], SEVERAL).await?;
        // Each view tells the server whether it has focus.
        c.focus(false)?;
        fixture.hears_focus(&c, false).await?;
        // They type where the focus is.
        fixture.ok(Some(alpha_pane), &["goto-tab", "2"]).await?;
        a.shows(gamma).await?;
        ensure!(c.session() == Some(alpha), "the view without focus moved");
        c.focus(true)?;
        fixture.hears_focus(&c, true).await?;
        fixture
            .ok(None, &["goto-tab", "1", "--client", &a.id])
            .await?;
        a.shows(alpha).await?;
        let named = ["goto-tab", "2", "--client", &a.id];
        fixture.ok(Some(alpha_pane), &named).await?;
        a.shows(gamma).await?;
        ensure!(c.session() == Some(alpha), "a command moved the other view");
        // Its own pane goes where it goes, not where that pane runs.
        fixture.ok(Some(of_a), &["prev-tab"]).await?;
        a.shows(alpha).await?;
        fixture.ok(Some(of_a), &["next-tab"]).await?;
        a.shows(gamma).await?;
        ensure!(c.session() == Some(alpha), "its pane moved the other view");

        // A key binding still moves its own view.
        c.press_next_tab()?;
        c.shows(gamma).await?;
        c.press_next_tab()?;
        c.shows(alpha).await?;
        ensure!(a.session() == Some(gamma), "a key moved the other view");

        // One that may neither leave its tab nor detach, as a kiosk: nothing
        // is said to have happened to it, and no tab is closed.
        kiosk.start.notify_one();
        kiosk.shows(alpha).await?;
        for (command, reason) in [
            ("next-tab", "does not show tab"),
            ("close-current-tab", "no tab was closed"),
            ("join-pane gamma", "the pane was not moved"),
            ("detach", "may not detach"),
        ] {
            let mut args: Vec<_> = command.split(' ').collect();
            args.extend(["--client", &kiosk.id]);
            let (accepted, said) = fixture.run(None, &args).await?;
            ensure!(!accepted && said.contains(reason), "{args:?}: {said}");
        }
        ensure!(kiosk.session() == Some(alpha), "the kiosk moved");
        ensure!(fixture.tabs().await? == ["alpha", "gamma"], "a tab closed");

        // Detaching the others leaves the one whose pane it is, and the
        // one that may not detach does not keep the rest attached.
        let others = ["detach", "--others"];
        let (accepted, said) = fixture.run(Some(of_a), &others).await?;
        ensure!(
            !accepted
                && said.contains(&format!("detached client {}", c.id))
                && said.contains(&format!("client {} may not detach", kiosk.id))
                && !said.contains(&a.id),
            "{said}"
        );
        ensure!(kiosk.session() == Some(alpha), "the kiosk detached");
        kiosk.handle.try_send(NativeAttachEvent::Close)?;
        let until = Instant::now() + support::HANG_GUARD;
        while !fixture
            .run(None, &["detach", "--client", &kiosk.id])
            .await?
            .1
            .contains(NOT_YOURS)
        {
            ensure!(Instant::now() < until, "the kiosk never closed");
        }
        let said = fixture.ok(None, &["next-tab"]).await?;
        a.shows(alpha).await.context(said)?;
        let said = fixture.ok(None, &["detach"]).await?;
        ensure!(said.contains(&a.id), "{said}");
        fixture.all_refused(None, &[], NONE).await?;
        ensure!(theirs.session() == Some(alpha), "their view moved");
        ensure!(fixture.tabs().await? == ["alpha", "gamma"], "a tab closed");
        Ok::<(), bmux_error::Error>(())
    };
    let checks = async {
        let result = scenario.await;
        for view in [&a, &c, &kiosk, &theirs] {
            // One that detached has no input left; one never started ends.
            let _ = view.handle.try_send(NativeAttachEvent::Close);
            view.start.notify_one();
        }
        result
    };
    let target = alpha.to_string();
    let attach = async |view: &View, client, host| {
        view.start.notified().await;
        run_native_with_client(client, &target, config.clone(), host).await
    };
    let (ended_a, ended_c, ended_k, ended_b, checks) =
        switchy_async::time::timeout(Duration::from_secs(300), async {
            switchy_async::join!(
                attach(&a, client_a, host_a),
                attach(&c, client_c, host_c),
                attach(&kiosk, client_k, host_k),
                attach(&theirs, client_b, host_b),
                checks,
            )
        })
        .await
        .context("attachments did not end")?;
    checks.with_context(|| {
        format!("a={ended_a:?} c={ended_c:?} kiosk={ended_k:?} theirs={ended_b:?}")
    })?;
    for ended in [ended_a?, ended_c?] {
        let how = format!("{:?}", ended.exit_reason);
        ensure!(how == "Detached" && ended.status_code == 0, "ended {how}");
    }
    ended_k?;
    ended_b?;
    drop(fixture.control);
    fixture.server.finish();
    Ok(())
}

// Native plugin configuration is process-global: this test keeps its own
// integration binary.
#[test]
fn shell_commands_act_on_an_attached_terminal_of_their_person() -> Result<()> {
    support::on_owned_runtime(2, exercise)
}
