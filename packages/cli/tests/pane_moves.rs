//! Panes of a real server that change their place, in their tab and between
//! tabs, while their programs run: a program keeps its process, loses and
//! doubles no output, and gets the input typed at it wherever it is.
#![cfg(all(unix, feature = "bundled-plugin-windows"))]

#[allow(dead_code)] // Shared process/path fixture supports other integration targets too.
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};

use bmux_attach_layout_protocol::{AttachFocusTarget, AttachRect, AttachScene};
use bmux_client::BmuxClient;
use bmux_contexts_plugin_api::{contexts_bindings_v1, contexts_state};
use bmux_pane_runtime_plugin_api::attach_runtime_commands::{self, client as attach};
use bmux_pane_runtime_plugin_api::attach_runtime_state::client as attach_state;
use bmux_pane_runtime_plugin_api::pane_runtime_events::{EVENT_KIND, PaneEvent};
use bmux_pane_runtime_plugin_api::pane_runtime_state::{self, PanePaddingSpec};
use bmux_pane_runtime_plugin_api::{
    attach_viewport_owner_v1::client as viewport, pane_runtime_commands::client as pane_commands,
    pane_runtime_floating_v1 as floating, pane_runtime_layout_v1 as layout,
    pane_runtime_moves_state_v1 as moves_state, pane_runtime_moves_v1 as moves,
};
use bmux_tabs_plugin_api::tabs_pane_moves_v1::client as tab_moves;
use switchy_uuid::Uuid;

/// The program every pane runs until its terminal closes. `flood N` writes the
/// numbers to N, `pause` reads on once there is a file `go`; any other line
/// goes to a file of the process's own.
const PROGRAM: &str = r#"#!/bin/sh
stty -echo
echo ready
while read -r line; do
    case $line in
        flood*)
            first=1
            while [ "$first" -lt "${line#flood }" ]; do
                seq "$first" $((first + 499))
                first=$((first + 500))
                sleep 0.002
            done ;;
        pause)
            echo paused
            while [ ! -e "${0%/*}/go" ]; do sleep 0.02; done ;;
        *) echo "$line" >> "$0.$$" ;;
    esac
done
"#;

struct Fixture {
    server: support::ServerEnv,
    client: BmuxClient,
}

impl Fixture {
    async fn start(label: &str) -> Self {
        let mut server = support::ServerEnv::new(label);
        let program = server.root().join("program");
        std::fs::write(&program, PROGRAM).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        server.write_config(&format!(
            "[general]\ndefault_shell = {}\n[behavior]\nrestore_last_layout = true\npane_shell_integration = false\n\
             [plugins.settings.\"bmux.snapshot\"]\ndebounce-ms = 100\n",
            serde_json::to_string(&program.to_string_lossy()).unwrap(),
        ));
        server.start();
        let client = connect(&server).await;
        Self { server, client }
    }

    /// Run a command that must succeed; what it printed.
    fn ok(&self, args: &[&str]) -> String {
        let output = self.server.run(args);
        support::assert_success(&output, &args.join(" "));
        String::from_utf8(output.stdout).unwrap()
    }

    /// Run a command that must fail, naming `reason`.
    fn refused(&self, args: &[&str], reason: &str) {
        let output = self.server.run(args);
        assert!(!output.status.success(), "{args:?} was accepted");
        let said = support::combined_output(&output);
        assert!(said.contains(reason), "{args:?}: {said}");
    }

    /// Start a tab of `name`; the id of its session.
    async fn tab(&mut self, name: &str) -> Uuid {
        self.ok(&["new-session", "--name", name]);
        self.session(name).await.expect("the new tab")
    }

    /// The session that runs in the tab `name`, if there is one.
    async fn session(&mut self, name: &str) -> Option<Uuid> {
        let contexts = contexts_state::client::list_contexts(&mut self.client)
            .await
            .unwrap();
        let named: Vec<_> = contexts
            .iter()
            .filter(|context| context.name.as_deref() == Some(name))
            .collect();
        assert!(named.len() <= 1, "{named:?}");
        let context = named.first()?.id;
        let bindings = contexts_bindings_v1::client::list_session_bindings(&mut self.client)
            .await
            .unwrap();
        let bound = bindings.iter().find(|bound| bound.context_id == context);
        Some(bound.expect("a tab with a session").session_id)
    }

    /// Split the active pane of `session` to the right; the new pane.
    async fn split(&mut self, session: Uuid) -> Uuid {
        pane_commands::split_pane(&mut self.client, session, None, "vertical".to_owned(), 50)
            .await
            .unwrap()
            .unwrap()
            .pane_id
    }

    /// A new floating pane of `session` that every session shows.
    async fn float_everywhere(&mut self, session: Uuid) -> Uuid {
        let options = floating::FloatingPaneOptions {
            target: None,
            placement: floating::FloatingPlacement {
                x: None,
                y: None,
                w: None,
                h: None,
            },
            z: None,
            layer: None,
            scope: Some("server_global".to_owned()),
            name: None,
            program: None,
            args: Vec::new(),
            cwd: None,
        };
        floating::client::create_pane(&mut self.client, session, options)
            .await
            .unwrap()
            .unwrap()
            .pane_id
    }

    /// The panes of `session` in their order, and the one with the focus.
    async fn panes(&mut self, session: Uuid) -> (Vec<Uuid>, Uuid) {
        let panes = pane_runtime_state::client::list_panes(&mut self.client, Some(session))
            .await
            .unwrap()
            .unwrap()
            .panes;
        let focused = panes.iter().find(|pane| pane.focused).unwrap().id;
        (panes.iter().map(|pane| pane.id).collect(), focused)
    }

    /// The session and the process of every pane, once each has one.
    async fn processes(&mut self) -> BTreeMap<Uuid, (Uuid, u32)> {
        let until = Instant::now() + support::HANG_GUARD;
        loop {
            let listed = pane_runtime_state::client::list_pane_processes(&mut self.client)
                .await
                .unwrap()
                .unwrap()
                .panes;
            let processes: BTreeMap<_, _> = listed
                .iter()
                .filter_map(|pane| Some((pane.pane_id, (pane.session_id, pane.pid?))))
                .collect();
            if processes.len() == listed.len() {
                return processes;
            }
            assert!(Instant::now() < until, "panes without a process");
            switchy_async::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The output of `pane` since `cursor` in whatever session it is, without
    /// a gap, once it ends in `end`.
    async fn output_until(&mut self, pane: Uuid, cursor: &mut u64, end: &str) -> String {
        let until = Instant::now() + support::HANG_GUARD;
        let mut output = Vec::new();
        loop {
            let session = self.processes().await[&pane].0;
            let read = attach_state::pane_output_cursor_state(
                &mut self.client,
                session,
                pane,
                *cursor,
                1 << 16,
            )
            .await
            .unwrap();
            // The pane may have moved between the two requests.
            if let Ok(read) = read {
                assert!(!read.stream_gap, "output was lost at {cursor}");
                assert_eq!(read.stream_start, *cursor);
                *cursor = read.stream_end;
                output.extend(read.data);
                if output.ends_with(end.as_bytes()) {
                    return String::from_utf8(output).unwrap();
                }
            }
            assert!(
                Instant::now() < until,
                "no {end:?} after {} bytes",
                output.len()
            );
        }
    }

    /// The lines the program with `pid` got, once there are `count`.
    async fn received(&self, pid: u32, count: usize) -> Vec<String> {
        let file = self.server.root().join(format!("program.{pid}"));
        let until = Instant::now() + support::HANG_GUARD;
        loop {
            let lines: Vec<_> = std::fs::read_to_string(&file)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect();
            if lines.len() >= count {
                return lines;
            }
            assert!(Instant::now() < until, "{pid} got only {lines:?}");
            switchy_async::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Wait until the server saved each session of `expected` with exactly its panes.
    async fn wait_saved(&self, expected: &BTreeMap<Uuid, BTreeSet<Uuid>>) {
        use bmux_snapshot_plugin_api::{SNAPSHOT_FILE_NAME, envelope::CombinedSnapshotEnvelope};
        let file = self
            .server
            .data_dir
            .join("runtime")
            .join(SNAPSHOT_FILE_NAME);
        let saved = || {
            let envelope: CombinedSnapshotEnvelope =
                serde_json::from_slice(&std::fs::read(&file).ok()?).ok()?;
            let part = |id| -> Option<serde_json::Value> {
                let section = envelope.sections.iter().find(|section| section.id == id)?;
                serde_json::from_slice(&section.bytes).ok()
            };
            let saved = part("bmux.pane_runtime/pane-runtime")?;
            let contexts = part("bmux.contexts/context-state")?;
            let id = |value: &serde_json::Value| value.as_str().unwrap().parse::<Uuid>().unwrap();
            let sessions = saved["sessions"].as_array()?.iter().map(|session| {
                let panes = session["panes"].as_array().unwrap();
                (
                    id(&session["session_id"]),
                    panes.iter().map(|pane| id(&pane["id"])).collect(),
                )
            });
            let tabs = contexts["session_by_context"].as_object()?;
            // One part is saved after the other: a tab made in between has its panes there
            // already, and itself only the next time.
            Some((
                sessions.collect::<BTreeMap<Uuid, BTreeSet<Uuid>>>(),
                tabs.values().map(id).collect::<BTreeSet<Uuid>>(),
            ))
        };
        let expected = (expected.clone(), expected.keys().copied().collect());
        let until = Instant::now() + support::HANG_GUARD;
        while saved().as_ref() != Some(&expected) {
            assert!(Instant::now() < until, "saved {:?}", saved());
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

async fn connect(server: &support::ServerEnv) -> BmuxClient {
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(server.runtime_dir.join("server.sock"));
    BmuxClient::connect(&endpoint, support::HANG_GUARD, "pane-moves")
        .await
        .unwrap()
}

/// A client attached to one session, with a screen of its own.
struct Screen {
    client: BmuxClient,
    session: Uuid,
}

impl Screen {
    async fn attach(server: &support::ServerEnv, session: Uuid, cols: u16, rows: u16) -> Self {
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
        viewport::claim_viewport(&mut client, session, cols, rows, 0, 0, 0, 0, 0, 0)
            .await
            .unwrap()
            .unwrap();
        Self { client, session }
    }

    /// Wait until it is told that its session looks different.
    async fn sees_a_change(&mut self) {
        let until = Instant::now() + support::HANG_GUARD;
        loop {
            for event in self.client.poll_events(64).await.unwrap() {
                if let bmux_client::ServerEvent::PluginBusEvent { kind, payload } = event
                    && kind == EVENT_KIND.as_str()
                    && let Ok(PaneEvent::AttachViewChanged { session_id, .. }) =
                        serde_json::from_slice(&payload)
                    && session_id == self.session
                {
                    return;
                }
            }
            assert!(Instant::now() < until, "not told of the change");
            switchy_async::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The panes on this screen, and the one with the focus.
    async fn shown(&mut self) -> (BTreeMap<Uuid, AttachRect>, Uuid) {
        let layout = attach_state::attach_layout_state(&mut self.client, self.session)
            .await
            .unwrap()
            .unwrap();
        let layout: serde_json::Value = serde_json::from_slice(&layout.encoded).unwrap();
        let scene: AttachScene = serde_json::from_value(layout["scene"].clone()).unwrap();
        let AttachFocusTarget::Pane { pane_id } = scene.focus else {
            panic!("no pane has the focus: {scene:?}");
        };
        let shown = scene
            .surfaces
            .iter()
            .filter_map(|surface| Some((surface.pane_id?, surface.rect)))
            .collect();
        (shown, pane_id)
    }
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_writes_all_the_time_loses_and_doubles_nothing() {
    const NUMBERS: usize = 100_000;
    let mut fixture = Fixture::start("pane-moves-output").await;
    let dev = fixture.tab("dev").await;
    let other = fixture.tab("other").await;
    let first = fixture.panes(dev).await.1;
    let pane = fixture.split(dev).await;
    let mut cursor = 0;
    fixture.output_until(pane, &mut cursor, "ready\r\n").await;
    let before = fixture.processes().await;
    // Its client goes on looking at the tab the pane leaves and comes back to.
    let mut screen = Screen::attach(&fixture.server, dev, 100, 30).await;
    let line = format!("flood {NUMBERS}\n").into_bytes();
    attach::attach_input(&mut screen.client, dev, line)
        .await
        .unwrap()
        .unwrap();

    // One client moves the pane on and on while another reads what it writes.
    let mut mover = connect(&fixture.server).await;
    let moving = switchy_async::task::spawn(async move {
        let mut home = dev;
        for round in 0..200 {
            let next = if home == dev { other } else { dev };
            let side = [moves::JoinSide::Left, moves::JoinSide::Down][round % 2];
            let moved = if round % 5 == 4 {
                moves::client::break_pane(&mut mover, home, Some(pane), None, false).await
            } else {
                moves::client::join_pane(&mut mover, home, Some(pane), next, None, side, false)
                    .await
            };
            home = moved.unwrap().unwrap().session_id;
        }
    });
    let end = format!("\n{NUMBERS}\r\n");
    let output = fixture.output_until(pane, &mut cursor, &end).await;
    moving.await.unwrap();
    // macOS's terminals write the `\r` of a line's end again when their queue was full at its
    // `\n`, whoever reads them.
    let output = if cfg!(target_os = "macos") {
        output.replace("\r\r\n", "\r\n")
    } else {
        output
    };

    let expected: String = (1..=NUMBERS)
        .map(|number| format!("{number}\r\n"))
        .collect();
    let differs = output
        .split_inclusive('\n')
        .zip(expected.split_inclusive('\n'))
        .find(|(written, due)| written != due);
    assert!(
        output == expected,
        "the output differs: {differs:?} (written, due), {} bytes of {}",
        output.len(),
        expected.len()
    );
    // Every program runs on; only the pane's session is another one.
    let after = fixture.processes().await;
    for (id, (_, process)) in &before {
        assert_eq!(after[id].1, *process);
    }
    assert_eq!(after[&first].0, dev);
    fixture.server.finish();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_typed_before_and_after_a_move_reaches_the_pane_in_order() {
    let mut fixture = Fixture::start("pane-moves-input").await;
    let dev = fixture.tab("dev").await;
    let other = fixture.tab("other").await;
    let pane = fixture.split(dev).await;
    fixture.output_until(pane, &mut 0, "ready\r\n").await;
    let process = fixture.processes().await[&pane].1;
    let (mut home, mut away) = (dev, other);
    for round in 0..20 {
        // Typed at whatever has the focus, which goes along.
        for (session, part) in [(home, "before"), (away, "after")] {
            let mut screen = Screen::attach(&fixture.server, session, 80, 24).await;
            let line = format!("{round} {part}\n").into_bytes();
            attach::attach_input(&mut screen.client, session, line)
                .await
                .unwrap()
                .unwrap();
            if part == "before" {
                moves::client::join_pane(
                    &mut screen.client,
                    home,
                    None,
                    away,
                    None,
                    moves::JoinSide::Right,
                    true,
                )
                .await
                .unwrap()
                .unwrap();
            }
        }
        std::mem::swap(&mut home, &mut away);
    }
    let expected: Vec<_> = (0..20)
        .flat_map(|round| [format!("{round} before"), format!("{round} after")])
        .collect();
    assert_eq!(fixture.received(process, 40).await, expected);
    // No other program got any of it.
    let files = std::fs::read_dir(fixture.server.root()).unwrap();
    let logs = files.filter(|file| {
        let name = file.as_ref().unwrap().file_name();
        name.to_string_lossy().starts_with("program.")
    });
    assert_eq!(logs.count(), 1);
    fixture.server.finish();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_of_different_sizes_see_the_new_place() {
    let mut fixture = Fixture::start("pane-moves-screens").await;
    let dev = fixture.tab("dev").await;
    let other = fixture.tab("other").await;
    let a = fixture.panes(dev).await.1;
    let b = fixture.split(dev).await;
    let d = fixture.panes(other).await.1;
    let mut large = Screen::attach(&fixture.server, dev, 160, 50).await;
    let mut small = Screen::attach(&fixture.server, other, 60, 20).await;

    // Within the tab: they change places, and the focus goes with its pane.
    let (places, focus) = large.shown().await;
    assert_eq!(focus, b);
    let session = ["--tab", "dev"];
    fixture.ok(&[&["swap-pane", "--direction", "left"][..], &session].concat());
    let (swapped, focus) = large.shown().await;
    assert_eq!((swapped[&a], swapped[&b]), (places[&b], places[&a]));
    assert_eq!(focus, b);
    fixture.ok(&[&["select-layout", "rows"][..], &session].concat());
    let (rows, _) = large.shown().await;
    assert_eq!((rows[&b].y, rows[&b].w), (0, 160));
    assert_eq!(rows[&a].y, rows[&b].h);
    fixture.ok(&[&["rotate-panes"][..], &session].concat());
    let (rotated, focus) = large.shown().await;
    assert_eq!((rotated[&a], rotated[&b], focus), (rows[&b], rows[&a], b));

    // To the other tab, whose client is smaller.
    let side = moves::JoinSide::Up;
    moves::client::join_pane(&mut fixture.client, dev, None, other, None, side, true)
        .await
        .unwrap()
        .unwrap();
    let (shown, focus) = large.shown().await;
    assert_eq!(shown.keys().copied().collect::<Vec<_>>(), [a]);
    assert_eq!((shown[&a].w, shown[&a].h, focus), (160, 50, a));
    let (shown, focus) = small.shown().await;
    assert_eq!((shown[&b].y, shown[&b].w, shown[&b].h), (0, 60, 10));
    assert_eq!((shown[&d].y, focus), (10, b));

    // Back, without the focus. Beside a pane that is not there it does not go.
    let refused = ["join-pane", "dev", "--tab", "other", "--stay", "--beside"];
    fixture.refused(
        &[&refused[..], &[&d.to_string()]].concat(),
        "not in the layout",
    );
    fixture.ok(&["join-pane", "dev", "--tab", "other", "--stay"]);
    let (shown, focus) = large.shown().await;
    assert_eq!((shown[&b].x, shown[&b].w, focus), (80, 80, a));
    assert_eq!(small.shown().await.0.len(), 1);
    fixture.server.finish();
}

// The places come back from the snapshot plugin's file.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(feature = "bundled-plugin-snapshot"),
    ignore = "needs the snapshot plugin"
)]
async fn a_tab_closes_with_its_last_pane_and_a_restart_finds_the_new_places() {
    let mut fixture = Fixture::start("pane-moves-restart").await;
    let dev = fixture.tab("dev").await;
    let gone = fixture.tab("gone").await;
    let a = fixture.panes(dev).await.1;
    let b = fixture.split(dev).await;
    let c = fixture.panes(gone).await.1;
    let padding = PanePaddingSpec {
        top: 1,
        right: 2,
        bottom: 1,
        left: 3,
        max_content_width: None,
        max_content_height: None,
        horizontal_alignment: "center".to_owned(),
        vertical_alignment: "center".to_owned(),
    };
    pane_commands::set_pane_padding(&mut fixture.client, gone, Some(c), padding.clone())
        .await
        .unwrap()
        .unwrap();
    let before = fixture.processes().await;

    let alone = ["--tab", "gone", "--stay"];
    for (command, reason) in [
        (&["break-pane"][..], "alone in its tab"),
        (&["join-pane", "gone"], "already"),
        (&["join-pane", "nowhere"], "no tab"),
        // Nobody is there to go along.
        (&["join-pane", "dev", "--tab", "gone"], "--stay"),
    ] {
        let alone = if command.len() > 2 { &[][..] } else { &alone };
        fixture.refused(&[command, alone].concat(), reason);
    }
    fixture.ok(&[
        "join-pane",
        "dev",
        "--tab",
        "gone",
        "--stay",
        "--beside",
        &a.to_string(),
    ]);
    assert_eq!(fixture.session("gone").await, None);
    // Without going along: there, and back.
    let pane = b.to_string();
    fixture.ok(&[
        "break-pane",
        "--tab",
        "dev",
        "--name",
        "aside",
        "--pane-id",
        &pane,
        "--stay",
    ]);
    let aside = fixture.session("aside").await.expect("the new tab");
    assert_eq!(fixture.processes().await[&b], (aside, before[&b].1));
    fixture.ok(&["join-pane", "dev", "--tab", "aside", "--stay"]);
    assert_eq!(fixture.session("aside").await, None);
    fixture.ok(&[
        "break-pane",
        "--tab",
        "dev",
        "--name",
        "own",
        "--pane-id",
        &b.to_string(),
        "--stay",
    ]);
    let own = fixture.session("own").await.expect("the new tab");
    let after = fixture.processes().await;
    assert_eq!(after.len(), 3);
    for (id, session) in [(a, dev), (b, own), (c, dev)] {
        assert_eq!(after[&id], (session, before[&id].1));
    }

    let places = BTreeMap::from([(dev, BTreeSet::from([a, c])), (own, BTreeSet::from([b]))]);
    fixture.wait_saved(&places).await;
    let order = fixture.panes(dev).await;
    assert_eq!(order, (vec![a, c], c));
    // The tabs' section is saved with the panes'.
    fixture.server.kill();
    fixture.server.start();
    fixture.client = connect(&fixture.server).await;
    assert_eq!(fixture.session("dev").await, Some(dev));
    assert_eq!(fixture.session("own").await, Some(own));
    assert_eq!(fixture.session("gone").await, None);
    let sessions: BTreeMap<_, _> = fixture
        .processes()
        .await
        .into_iter()
        .map(|(pane, (session, _))| (pane, session))
        .collect();
    assert_eq!(sessions, BTreeMap::from([(a, dev), (b, own), (c, dev)]));
    assert_eq!(fixture.panes(dev).await, order);
    let kept = pane_runtime_state::client::pane_padding(&mut fixture.client, dev, Some(c))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.runtime_override, Some(padding));
    fixture.server.finish();
}

/// The rest of what was typed into a pane would be lost with the right to type into its tab.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pane_moves_once_its_program_has_read_what_was_typed() {
    // More than a terminal holds for a program that does not read.
    const LINES: usize = 5_000;
    let mut fixture = Fixture::start("pane-moves-stalled").await;
    let dev = fixture.tab("dev").await;
    let other = fixture.tab("other").await;
    let pane = fixture.split(dev).await;
    let mut cursor = 0;
    fixture.output_until(pane, &mut cursor, "ready\r\n").await;
    let process = fixture.processes().await[&pane];
    let mut typist = Screen::attach(&fixture.server, dev, 80, 24).await;
    let lines: Vec<_> = (0..LINES).map(|line| format!("line {line:05}")).collect();
    let paste = format!("pause\n{}\n", lines.join("\n")).into_bytes();
    let typing = switchy_async::task::spawn(async move {
        // Answered only once it is read, or as not confirmed after a while.
        let _ = attach::attach_input(&mut typist.client, dev, paste).await;
        typist
    });
    fixture.output_until(pane, &mut cursor, "paused\r\n").await;
    let pane_id = pane.to_string();
    let moves = [
        ["break-pane", "--stay", "--pane-id", &pane_id].to_vec(),
        ["join-pane", "other", "--stay", "--pane-id", &pane_id].to_vec(),
    ];
    for command in &moves {
        fixture.refused(command, "has not read all of its input");
    }
    assert_eq!(fixture.processes().await[&pane], process);
    assert_eq!(fixture.session("tab-1").await, None);
    std::fs::write(fixture.server.root().join("go"), "").unwrap();
    assert_eq!(fixture.received(process.1, LINES).await, lines);
    drop(typing.await.unwrap());
    fixture.ok(&moves[1]);
    assert_eq!(fixture.processes().await[&pane], (other, process.1));
    fixture.server.finish();
}

/// What `break-pane` names when it could neither create the tab nor put the pane back, and what a
/// shell means by its own pane.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pane_without_a_tab_is_brought_into_one() {
    let mut fixture = Fixture::start("pane-moves-stranded").await;
    let dev = fixture.tab("dev").await;
    let first = fixture.panes(dev).await.1;
    let pane = fixture.split(dev).await;
    let before = fixture.processes().await;
    let stranded = moves::client::break_pane(&mut fixture.client, dev, Some(pane), None, false)
        .await
        .unwrap()
        .unwrap()
        .session_id;
    let session = stranded.to_string();
    fixture.ok(&["join-pane", "dev", "--tab", &session, "--stay"]);
    assert_eq!(fixture.processes().await, before);
    assert_eq!(fixture.panes(dev).await.0, [first, pane]);

    let mut swap = fixture
        .server
        .command(&["swap-pane", "--direction", "left"]);
    let output = swap.env("BMUX_PANE_ID", pane.to_string()).output().unwrap();
    support::assert_success(&output, "swap-pane");
    assert_eq!(fixture.panes(dev).await.0, [pane, first]);
    fixture.server.finish();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_takes_rights_in_both_sessions() {
    use bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneCommandError;
    use bmux_permissions_plugin_api::permissions_commands::client as permissions;
    let mut fixture = Fixture::start("pane-moves-rights").await;
    let dev = fixture.tab("dev").await;
    let other = fixture.tab("other").await;
    let pane = fixture.split(dev).await;
    let before = fixture.processes().await;
    let mut guest = connect(&fixture.server).await;
    let id = bmux_clients_plugin_api::clients_state::client::current_client(&mut guest)
        .await
        .unwrap()
        .unwrap()
        .id
        .to_string();
    let side = moves::JoinSide::Right;
    for watched in [dev, other] {
        let role = |role: &str| (watched.to_string(), id.clone(), role.to_owned());
        let (session, client, observer) = role("observer");
        permissions::grant(&mut fixture.client, session, client, observer)
            .await
            .unwrap();
        let denied = moves::client::join_pane(&mut guest, dev, Some(pane), other, None, side, true)
            .await
            .unwrap();
        assert!(
            matches!(denied, Err(PaneCommandError::Denied { .. })),
            "{denied:?}"
        );
        if watched == dev {
            let denied = moves::client::break_pane(&mut guest, dev, Some(pane), None, true)
                .await
                .unwrap();
            assert!(
                matches!(denied, Err(PaneCommandError::Denied { .. })),
                "{denied:?}"
            );
        }
        assert_eq!(fixture.processes().await, before);
        let (session, client, writer) = role("writer");
        permissions::grant(&mut fixture.client, session, client, writer)
            .await
            .unwrap();
    }
    moves::client::join_pane(&mut guest, dev, Some(pane), other, None, side, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fixture.processes().await[&pane].0, other);
    fixture.server.finish();
}

/// A floating pane of every session, in focus in a tab that is not its own: it moves, not the
/// tiled pane behind it, and it is its own tab's rights and its own input that count.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pane_of_every_session_moves_out_of_the_tab_it_is_in() {
    use bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneCommandError;
    use bmux_permissions_plugin_api::permissions_commands::client as permissions;
    let mut fixture = Fixture::start("pane-moves-shared").await;
    let dev = fixture.tab("dev").await;
    let other = fixture.tab("other").await;
    let third = fixture.tab("third").await;
    let behind = fixture.split(other).await;
    let shared = fixture.float_everywhere(dev).await;
    let before = fixture.processes().await;
    let mut viewer = Screen::attach(&fixture.server, other, 100, 30).await;
    let mut watcher = Screen::attach(&fixture.server, third, 100, 30).await;
    floating::client::activate_pane(&mut viewer.client, other, shared)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(viewer.shown().await.1, shared);
    assert!(watcher.shown().await.0.contains_key(&shared));

    // Whose focus counts: the caller's, or that of the client it names.
    let id = bmux_clients_plugin_api::clients_state::client::current_client(&mut viewer.client)
        .await
        .unwrap()
        .unwrap()
        .id;
    let place = |session_id, pane_id| moves_state::PanePlace {
        session_id,
        pane_id,
    };
    let mine = moves_state::client::pane_to_move(&mut viewer.client, other, None, None).await;
    assert_eq!(mine.unwrap().unwrap(), place(dev, shared));
    for (of, expected) in [(Some(id), place(dev, shared)), (None, place(other, behind))] {
        let client = &mut fixture.client;
        let found = moves_state::client::pane_to_move(client, other, None, of).await;
        assert_eq!(found.unwrap().unwrap(), expected);
    }

    // It has no place to exchange, and the pane behind it stays where it is.
    let order = fixture.panes(other).await.0;
    let side = layout::PaneSide::Previous;
    let refused = layout::client::swap_pane(&mut viewer.client, other, None, side).await;
    let refused = format!("{:?}", refused.unwrap().unwrap_err());
    assert!(refused.contains("a floating pane"), "{refused}");
    assert_eq!(fixture.panes(other).await.0, order);

    // The rights in the tab the pane is in.
    let side = moves::JoinSide::Right;
    for (role, allowed) in [("observer", false), ("writer", true)] {
        permissions::grant(
            &mut fixture.client,
            dev.to_string(),
            id.to_string(),
            role.to_owned(),
        )
        .await
        .unwrap();
        if allowed {
            break;
        }
        let client = &mut viewer.client;
        let denied = [
            moves::client::break_pane(client, other, None, None, false).await,
            moves::client::join_pane(client, other, None, third, None, side, false).await,
        ];
        for denied in denied {
            let denied = denied.unwrap();
            assert!(
                matches!(denied, Err(PaneCommandError::Denied { .. })),
                "{denied:?}"
            );
        }
        assert_eq!(fixture.processes().await, before);
    }

    // What its program has not read yet.
    let mut cursor = 0;
    fixture.output_until(shared, &mut cursor, "ready\r\n").await;
    let paste = format!("pause\n{}", "0123456789\n".repeat(5_000)).into_bytes();
    let typing = switchy_async::task::spawn(async move {
        let _ = attach::attach_input(&mut viewer.client, other, paste).await;
        viewer
    });
    fixture
        .output_until(shared, &mut cursor, "paused\r\n")
        .await;
    let pane_id = shared.to_string();
    let named = [
        "break-pane",
        "--stay",
        "--tab",
        "other",
        "--pane-id",
        &pane_id,
    ];
    fixture.refused(&named, "has not read all of its input");
    std::fs::write(fixture.server.root().join("go"), "").unwrap();
    let process = before[&shared].1;
    assert_eq!(fixture.received(process, 5_000).await.len(), 5_000);
    let mut viewer = typing.await.unwrap();

    // Every tab that showed it hears of the move.
    watcher.client.subscribe_events().await.unwrap();
    while !watcher.client.poll_events(64).await.unwrap().is_empty() {}
    let name = Some("own".to_owned());
    let own = tab_moves::break_pane(&mut viewer.client, Some(other), None, name, false)
        .await
        .unwrap()
        .unwrap()
        .session_id;
    watcher.sees_a_change().await;
    assert_eq!(fixture.processes().await[&shared], (own, process));
    assert_eq!(fixture.panes(own).await, (vec![shared], shared));
    assert!(!watcher.shown().await.0.contains_key(&shared));
    let (shown, focused) = viewer.shown().await;
    assert!(!shown.contains_key(&shared));
    assert_eq!(focused, behind);

    // From a shell in such a pane, too.
    let shared = fixture.float_everywhere(dev).await;
    let process = fixture.processes().await[&shared].1;
    let mut join = fixture.server.command(&["join-pane", "own", "--stay"]);
    let output = join
        .env("BMUX_PANE_ID", shared.to_string())
        .output()
        .unwrap();
    support::assert_success(&output, "join-pane");
    assert_eq!(fixture.processes().await[&shared], (own, process));
    fixture.server.finish();
}
