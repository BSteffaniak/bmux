//! Floating panes of a real server whose panes run live programs: every
//! command acts on its own session's, a floating pane keeps its program
//! through hiding, tiling and detaching, and its place through every size of
//! the screen and a restart of the server.
#![cfg(all(unix, feature = "bundled-plugin-windows"))]

#[allow(dead_code)] // Shared process/path fixture supports other integration targets too.
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};

use bmux_attach_layout_protocol::{AttachFocusTarget, AttachRect, AttachScene, AttachSurfaceKind};
use bmux_client::BmuxClient;
use bmux_pane_runtime_plugin_api::attach_runtime_commands::{self, client as attach};
use bmux_pane_runtime_plugin_api::pane_runtime_state::{self, FloatingPaneSummary};
use bmux_pane_runtime_plugin_api::{
    attach_runtime_state, attach_viewport_owner_v1::client as viewport,
    pane_runtime_floating_v1::client as floating,
};
use bmux_sessions_plugin_api::sessions_state;
use switchy_uuid::Uuid;

struct Fixture {
    server: support::ServerEnv,
    client: BmuxClient,
}

impl Fixture {
    async fn start(label: &str) -> Self {
        let mut server = support::ServerEnv::new(label);
        // The program every pane runs until its terminal closes.
        let program = server.root().join("program");
        std::fs::write(&program, "#!/bin/sh\nwhile read -r line; do :; done\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        server.write_config(&format!(
            "[general]\ndefault_shell = {}\n[behavior]\npane_shell_integration = false\n",
            serde_json::to_string(&program.to_string_lossy()).unwrap(),
        ));
        server.start();
        let client = connect(&server).await;
        Self { server, client }
    }

    /// Run a command that must succeed, in `session`.
    fn ok(&self, session: Uuid, args: &[&str]) -> String {
        let session = session.to_string();
        let args = [args, &["--session", &session]].concat();
        let output = self.server.run(&args);
        support::assert_success(&output, &args.join(" "));
        String::from_utf8(output.stdout).unwrap()
    }

    /// Run a command that must fail, naming `reason`.
    fn refused(&self, session: Uuid, args: &[&str], reason: &str) {
        let session = session.to_string();
        let output = self.server.run(&[args, &["--session", &session]].concat());
        assert!(!output.status.success(), "{args:?} was accepted");
        let said = support::combined_output(&output);
        assert!(said.contains(reason), "{args:?}: {said}");
    }

    /// Start a tab of `name`; the id of its session.
    async fn session(&mut self, name: &str) -> Uuid {
        let before = self.sessions().await;
        let output = self.server.run(&["new-session", "--name", name]);
        support::assert_success(&output, "new-session");
        let after = self.sessions().await;
        *after.difference(&before).next().expect("a new session")
    }

    async fn sessions(&mut self) -> BTreeSet<Uuid> {
        sessions_state::client::list_sessions(&mut self.client)
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect()
    }

    /// Open a floating pane in `session`; its id.
    fn float(&self, session: Uuid, args: &[&str]) -> Uuid {
        let printed = self.ok(session, &[&["create-floating-pane"], args].concat());
        let (_, id) = printed.trim().rsplit_once(' ').unwrap();
        id.parse().unwrap()
    }

    async fn floating(&mut self, session: Uuid) -> Vec<FloatingPaneSummary> {
        pane_runtime_state::client::list_floating_panes(&mut self.client, session)
            .await
            .unwrap()
            .unwrap()
            .panes
    }

    async fn focused(&mut self, session: Uuid) -> Uuid {
        pane_runtime_state::client::list_panes(&mut self.client, Some(session))
            .await
            .unwrap()
            .unwrap()
            .panes
            .into_iter()
            .find(|pane| pane.focused)
            .expect("a focused pane")
            .id
    }

    /// The process of every pane, once every pane has one.
    async fn processes(&mut self) -> BTreeMap<Uuid, u32> {
        let until = Instant::now() + support::HANG_GUARD;
        loop {
            let listed = pane_runtime_state::client::list_pane_processes(&mut self.client)
                .await
                .unwrap()
                .unwrap()
                .panes;
            let processes: BTreeMap<_, _> = listed
                .iter()
                .filter_map(|pane| Some((pane.pane_id, pane.pid?)))
                .collect();
            if processes.len() == listed.len() {
                return processes;
            }
            assert!(Instant::now() < until, "panes without a process");
            switchy_async::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn connect(server: &support::ServerEnv) -> BmuxClient {
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(server.runtime_dir.join("server.sock"));
    BmuxClient::connect(&endpoint, support::HANG_GUARD, "floating-panes")
        .await
        .unwrap()
}

/// A client attached to one session, with a screen of its own.
struct Screen {
    client: BmuxClient,
    session: Uuid,
}

impl Screen {
    async fn attach(server: &support::ServerEnv, session: Uuid) -> Self {
        let mut client = connect(server).await;
        let selector = attach_runtime_commands::SessionSelector {
            id: Some(session),
            name: None,
        };
        let grant = attach::attach_session(&mut client, selector, true)
            .await
            .unwrap()
            .unwrap();
        attach::attach_open(&mut client, session, grant.token)
            .await
            .unwrap()
            .unwrap();
        Self { client, session }
    }

    /// Give this client `cols` by `rows`, and the session its size.
    async fn resize(&mut self, cols: u16, rows: u16) {
        viewport::claim_viewport(&mut self.client, self.session, cols, rows, 0, 0, 0, 0, 0, 0)
            .await
            .unwrap()
            .unwrap();
    }

    async fn scene(&mut self) -> AttachScene {
        let layout =
            attach_runtime_state::client::attach_layout_state(&mut self.client, self.session)
                .await
                .unwrap()
                .unwrap();
        let layout: serde_json::Value = serde_json::from_slice(&layout.encoded).unwrap();
        serde_json::from_value(layout["scene"].clone()).unwrap()
    }

    /// The floating panes on this screen, and the pane with the focus.
    async fn shown(&mut self) -> (BTreeMap<Uuid, AttachRect>, Uuid) {
        let scene = self.scene().await;
        let AttachFocusTarget::Pane { pane_id } = scene.focus else {
            panic!("no pane has the focus: {scene:?}");
        };
        let shown = scene
            .surfaces
            .iter()
            .filter(|surface| surface.visible && surface.kind == AttachSurfaceKind::FloatingPane)
            .map(|surface| (surface.pane_id.unwrap(), surface.rect))
            .collect();
        (shown, pane_id)
    }
}

fn rect(pane: &FloatingPaneSummary) -> [u16; 4] {
    [pane.x, pane.y, pane.w, pane.h]
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_act_on_the_floating_panes_of_their_own_session() {
    let mut fixture = Fixture::start("floating-sessions").await;
    let dev = fixture.session("dev").await;
    let other = fixture.session("other").await;
    let tiled = fixture.focused(dev).await;
    let theirs = [fixture.float(other, &[]), fixture.float(other, &[])];
    let first = fixture.float(dev, &["--w", "50%", "--h", "50%"]);
    let second = fixture.float(dev, &["--x", "5", "--y", "3", "--w", "20", "--h", "8"]);
    let untouched = fixture.floating(other).await;

    // Unsized, a session has 80 by 24. A pane without a place is in the middle.
    let ours = fixture.floating(dev).await;
    assert_eq!(rect(&ours[0]), [20, 6, 40, 12]);
    assert_eq!(rect(&ours[1]), [5, 3, 20, 8]);
    assert_eq!(fixture.focused(dev).await, second);

    fixture.ok(
        dev,
        &[
            "move-active-floating-pane",
            "--direction",
            "right",
            "--cells",
            "4",
        ],
    );
    fixture.ok(
        dev,
        &[
            "resize-active-floating-pane",
            "--direction",
            "down",
            "--cells",
            "2",
        ],
    );
    assert_eq!(rect(&fixture.floating(dev).await[1]), [9, 3, 20, 10]);
    fixture.ok(dev, &["focus-next-floating-pane"]);
    assert_eq!(fixture.focused(dev).await, first);
    fixture.ok(dev, &["lower-active-floating-pane"]);
    let ours = fixture.floating(dev).await;
    assert!(ours[0].z < ours[1].z, "{ours:?}");
    fixture.ok(dev, &["raise-active-floating-pane"]);
    let ours = fixture.floating(dev).await;
    assert!(ours[0].z > ours[1].z, "{ours:?}");

    // A pane of another session is not this one's, and asking changes neither.
    let foreign = theirs[0].to_string();
    fixture.refused(
        dev,
        &["focus-floating-pane", "--pane-id", &foreign],
        "floating",
    );
    assert_eq!(fixture.focused(dev).await, first);
    assert_eq!(fixture.floating(dev).await, ours);

    // Hidden programs go on running, and a hidden pane is not the active one.
    let running = fixture.processes().await;
    fixture.ok(dev, &["toggle-floating-panes"]);
    assert!(fixture.floating(dev).await.iter().all(|pane| !pane.visible));
    assert_eq!(fixture.focused(dev).await, tiled);
    fixture.refused(dev, &["close-active-floating-pane"], "no floating panes");
    assert_eq!(fixture.processes().await, running);
    fixture.ok(dev, &["toggle-floating-panes"]);
    assert_eq!(fixture.floating(dev).await, ours);

    // Closing the last one leaves the tab, and the next toggle opens another.
    fixture.ok(dev, &["close-active-floating-pane"]);
    assert_eq!(fixture.focused(dev).await, second);
    fixture.ok(dev, &["close-active-floating-pane"]);
    assert_eq!(fixture.floating(dev).await, []);
    assert_eq!(fixture.focused(dev).await, tiled);
    fixture.ok(dev, &["toggle-floating-panes"]);
    let opened = fixture.floating(dev).await;
    assert_eq!(opened.len(), 1);
    assert_eq!(fixture.focused(dev).await, opened[0].pane_id);

    assert_eq!(fixture.floating(other).await, untouched);
    fixture.server.finish();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tiled_pane_floats_and_returns_with_its_program() {
    let mut fixture = Fixture::start("floating-tiled").await;
    let dev = fixture.session("dev").await;
    let only = fixture.focused(dev).await;
    fixture.refused(dev, &["toggle-pane-floating"], "only tiled pane");
    fixture.ok(dev, &["split-pane", "--direction", "vertical"]);
    let pane = fixture.focused(dev).await;
    assert_ne!(pane, only);
    let running = fixture.processes().await;

    fixture.ok(dev, &["toggle-pane-floating"]);
    let floating = fixture.floating(dev).await;
    assert_eq!(floating[0].pane_id, pane);
    assert_eq!(fixture.focused(dev).await, pane);
    fixture.ok(dev, &["toggle-pane-floating"]);
    assert_eq!(fixture.floating(dev).await, []);
    assert_eq!(fixture.focused(dev).await, pane);
    fixture.ok(
        dev,
        &["toggle-pane-floating", "--pane-id", &only.to_string()],
    );
    assert_eq!(fixture.floating(dev).await[0].pane_id, only);
    assert_eq!(fixture.processes().await, running);
    fixture.server.finish();
}

// The panes come back from the snapshot plugin's file.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(feature = "bundled-plugin-snapshot"),
    ignore = "needs the snapshot plugin"
)]
async fn floating_panes_fit_the_screen_and_survive_detach_and_restart() {
    let mut fixture = Fixture::start("floating-screens").await;
    let dev = fixture.session("dev").await;
    let other = fixture.session("other").await;
    let mut large = Screen::attach(&fixture.server, dev).await;
    let mut small = Screen::attach(&fixture.server, dev).await;
    large.resize(160, 50).await;
    let corner = fixture.float(dev, &["--x", "120", "--y", "38", "--w", "40", "--h", "12"]);
    let share = fixture.float(dev, &["--w", "50%", "--h", "50%", "--scope", "session"]);
    let of_other = fixture.float(other, &["--z", "7"]);
    // One client's own pane has no client after a restart, and waits for the next.
    let of_client = fixture.float(other, &["--scope", "client"]);
    let (placed, focus) = large.shown().await;
    assert_eq!(focus, share);
    assert_eq!(placed.len(), 2);

    // On a small screen every pane is in reach, and comes back on the large one.
    small.resize(60, 20).await;
    let (fitted, _) = small.shown().await;
    assert_eq!(fitted.len(), 2);
    for rect in fitted.values() {
        assert!(rect.x + rect.w <= 60 && rect.y + rect.h <= 20, "{fitted:?}");
    }
    assert_eq!((fitted[&share].w, fitted[&share].h), (30, 10));
    assert_eq!(large.shown().await.0, fitted);
    large.resize(160, 50).await;
    assert_eq!(large.shown().await.0, placed);

    // A click focuses and raises, for everyone who shows the session.
    floating::activate_pane(&mut large.client, dev, corner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(small.shown().await.1, corner);

    let mut owner = Screen::attach(&fixture.server, other).await;
    assert!(owner.shown().await.0.contains_key(&of_client));
    let own = fixture.floating(other).await[1].clone();
    assert_eq!(own.pane_id, of_client);
    assert!(own.client_id.is_some());

    let running = fixture.processes().await;
    let before = (fixture.floating(dev).await, fixture.floating(other).await);
    assert!(before.0[0].z > before.0[1].z);
    drop((large, small));
    let mut back = Screen::attach(&fixture.server, dev).await;
    back.resize(160, 50).await;
    assert_eq!(fixture.floating(dev).await, before.0);
    assert_eq!(back.shown().await.1, corner);
    assert_eq!(fixture.processes().await, running);

    fixture.ok(dev, &["toggle-floating-panes"]);
    let hidden = fixture.floating(dev).await;
    drop(back);
    fixture.server.stop();
    fixture.server.start();
    fixture.client = connect(&fixture.server).await;
    assert_eq!(fixture.floating(dev).await, hidden);
    drop(owner);
    let mut waiting = before.1;
    waiting[1].client_id = None;
    assert_eq!(fixture.floating(other).await, waiting);
    assert_eq!(waiting[0].pane_id, of_other);
    let mut owner = Screen::attach(&fixture.server, other).await;
    assert!(owner.shown().await.0.contains_key(&of_client));
    assert!(fixture.floating(other).await[1].client_id.is_some());
    let mut back = Screen::attach(&fixture.server, dev).await;
    back.resize(160, 50).await;
    assert_eq!(back.shown().await.0, BTreeMap::new());
    fixture.ok(dev, &["toggle-floating-panes"]);
    assert_eq!(back.shown().await, (placed, corner));
    fixture.server.finish();
}
