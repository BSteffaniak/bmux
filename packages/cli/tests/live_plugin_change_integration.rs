//! Replacing a dynamic plugin in a real server that keeps running.
//!
//! `examples/live-plugin` is packaged several times as editions that answer
//! differently. The server starts with one, then `host-plugins` moves it to
//! others while a client stays connected.
#![cfg(unix)]
#[path = "support/packaging.rs"]
mod packaging;
#[allow(dead_code)] // Reuse isolated paths and binary selection only.
mod support;

use bmux_client::{BmuxClient, ServerEvent, StreamingBmuxClient};
use bmux_ipc::InvokeServiceKind;
use bmux_plugin_sdk::host_points::host_plugins_types::{Change, RunningPlugin};
use bmux_plugin_sdk::host_points::{
    host_plugins_commands, host_plugins_events, host_plugins_state,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PLUGIN: &str = "example.live";
/// Reloads whose memory is measured.
const RELOADS: usize = 20;

/// Package `edition` of the live plugin and keep a copy of its library: every
/// edition builds to the same path.
fn package(edition: &str, into: &Path) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("examples/live-plugin/Cargo.toml");
    let built = packaging::package_plugin_component_with_env(
        &manifest,
        &format!("live-{edition}"),
        "backend",
        &[("BMUX_LIVE_PLUGIN_EDITION", edition)],
    );
    let extension = built.extension().expect("library extension");
    let library = into
        .join(format!("live-{edition}"))
        .with_extension(extension);
    std::fs::copy(&built, &library).expect("keep edition");
    library
}

/// A server whose config selects the live plugin by one manifest path, whose
/// content the test changes.
struct Fixture {
    server: support::ServerEnv,
    manifest: PathBuf,
    editions: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let server = support::ServerEnv::new(label);
        let editions = server.root().join("plugins").join(PLUGIN);
        std::fs::create_dir_all(&editions).expect("create plugin dir");
        let manifest = editions.join("plugin.toml");
        server.write_config(&format!(
            "[plugins.sources.\"{PLUGIN}\"]\nsource = \"dynamic\"\nmanifest = {:?}\n",
            manifest.display().to_string()
        ));
        Self {
            server,
            manifest,
            editions,
        }
    }

    /// Make `edition` the installed one.
    fn install(&self, edition: &Path) {
        std::fs::write(&self.manifest, packaging::sidecar(edition)).expect("write sidecar");
    }

    async fn connect(&self, name: &str) -> BmuxClient {
        let endpoint =
            bmux_ipc::IpcEndpoint::UnixSocket(self.server.runtime_dir.join("server.sock"));
        BmuxClient::connect(&endpoint, support::HANG_GUARD, name)
            .await
            .expect("connect")
    }
}

async fn invoke<Q: serde::Serialize, R: serde::de::DeserializeOwned>(
    client: &mut BmuxClient,
    (capability, kind, interface, operation): (&str, InvokeServiceKind, &str, &str),
    payload: &Q,
) -> Result<R, String> {
    let bytes = bmux_plugin_sdk::encode_service_message(payload).expect("encode request");
    let response = switchy_async::time::timeout(
        support::HANG_GUARD,
        client.invoke_service_raw(capability, kind, interface, operation, bytes),
    )
    .await
    .unwrap_or_else(|_| panic!("{interface}/{operation} never completed"))
    .map_err(|error| format!("{error:#}"))?;
    Ok(bmux_plugin_sdk::decode_service_message(&response).expect("decode response"))
}

async fn sync(client: &mut BmuxClient, reload: bool) -> Change {
    invoke(
        client,
        (
            "bmux.plugins.manage",
            InvokeServiceKind::Command,
            host_plugins_commands::INTERFACE_ID_STR,
            host_plugins_commands::OP_SYNC.as_str(),
        ),
        &host_plugins_commands::client::SyncRequest {
            plugin_id: PLUGIN.to_string(),
            reload,
        },
    )
    .await
    .expect("sync")
}

async fn running(client: &mut BmuxClient) -> Vec<RunningPlugin> {
    invoke(
        client,
        (
            "bmux.plugins.read",
            InvokeServiceKind::Query,
            host_plugins_state::INTERFACE_ID_STR,
            host_plugins_state::OP_RUNNING.as_str(),
        ),
        &(),
    )
    .await
    .expect("running plugins")
}

async fn edition(client: &mut BmuxClient) -> Result<String, String> {
    invoke(
        client,
        (
            "example.live.use",
            InvokeServiceKind::Query,
            "live-state/v1",
            "edition",
        ),
        &(),
    )
    .await
}

async fn bump(client: &mut BmuxClient) -> u64 {
    invoke(
        client,
        (
            "example.live.use",
            InvokeServiceKind::Command,
            "live-commands/v1",
            "bump",
        ),
        &(),
    )
    .await
    .expect("bump")
}

#[derive(serde::Serialize)]
struct Hold {
    millis: u64,
}

/// The next payload of `kind` that `ready` accepts.
async fn event(
    client: &mut StreamingBmuxClient,
    wanted: &str,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    switchy_async::time::timeout(support::HANG_GUARD, async {
        loop {
            let received = client.event_receiver().recv().await.expect("event stream");
            if let ServerEvent::PluginBusEvent { kind, payload } = received
                && kind == wanted
            {
                let value = serde_json::from_slice(&payload).expect("JSON event");
                if ready(&value) {
                    return value;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no matching {wanted} event"))
}

/// The server's resident memory in KiB.
fn resident_kib(pid: u32) -> u64 {
    let output = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .expect("run ps");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("resident size")
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_server_replaces_and_restores_a_plugin() {
    let mut fixture = Fixture::new("live-plugin");
    let one = package("one", &fixture.editions);
    let two = package("two", &fixture.editions);
    let broken = package("broken", &fixture.editions);
    fixture.install(&one);
    fixture.server.start();
    let mut client = fixture.connect("live-plugin-test").await;
    let mut watcher =
        StreamingBmuxClient::from_client(fixture.connect("live-plugin-watcher").await).unwrap();
    watcher.enable_event_push().await.unwrap();

    assert_eq!(edition(&mut client).await.unwrap(), "one");
    assert_eq!(bump(&mut client).await, 1);
    assert_eq!(bump(&mut client).await, 2);
    assert_eq!(sync(&mut client, false).await, Change::Unchanged);

    // A call under way finishes on the instance that took it.
    let mut holder = fixture.connect("live-plugin-holder").await;
    let held = switchy_async::task::spawn(async move {
        invoke::<_, String>(
            &mut holder,
            (
                "example.live.use",
                InvokeServiceKind::Command,
                "live-commands/v1",
                "hold",
            ),
            &Hold { millis: 1500 },
        )
        .await
    });
    switchy_async::time::sleep(Duration::from_millis(300)).await;
    fixture.install(&two);
    assert_eq!(sync(&mut client, false).await, Change::Replaced);
    assert_eq!(held.await.unwrap().unwrap(), "one");
    assert_eq!(edition(&mut client).await.unwrap(), "two");
    assert_eq!(bump(&mut client).await, 1, "a fresh instance");
    assert!(
        fixture.server.server_output().contains("live: one is gone"),
        "the replaced instance was dropped"
    );

    // Clients that were attached all along hear that the set of plugins
    // changed, and then what the new instance publishes.
    event(
        &mut watcher,
        host_plugins_events::STATE_KIND.as_str(),
        |set| {
            set["revision"]
                .as_u64()
                .is_some_and(|revision| revision >= 1)
        },
    )
    .await;
    event(&mut watcher, "example.live/live-events", |counted| {
        counted["edition"] == "two" && counted["value"] == 1
    })
    .await;

    // The server's commands reach the new instance too.
    let ran: bmux_plugin_sdk::PluginCliCommandResponse = invoke(
        &mut client,
        (
            bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY,
            InvokeServiceKind::Command,
            bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1,
            bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1,
        ),
        &bmux_plugin_sdk::PluginCliCommandRequest::new(PLUGIN.into(), "edition".into(), Vec::new()),
    )
    .await
    .unwrap();
    assert_eq!(ran.exit_code, 0, "{ran:?}");

    // An edition that does not start leaves the one before it running.
    fixture.install(&broken);
    let change = sync(&mut client, false).await;
    assert!(
        matches!(&change, Change::RolledBack { error } if error.contains("does not start")),
        "{change:?}"
    );
    assert_eq!(edition(&mut client).await.unwrap(), "two");
    assert!(
        running(&mut client)
            .await
            .iter()
            .any(|plugin| plugin.id == PLUGIN && plugin.live_reload)
    );

    // Each reload keeps one more library image and nothing else.
    fixture.install(&two);
    let pid = fixture.server.server_pid().expect("server pid");
    assert_eq!(sync(&mut client, true).await, Change::Replaced);
    let before = resident_kib(pid);
    for _ in 0..RELOADS {
        assert_eq!(sync(&mut client, true).await, Change::Replaced);
        assert_eq!(bump(&mut client).await, 1);
    }
    let after = resident_kib(pid);
    let per_reload = after.saturating_sub(before) / RELOADS as u64;
    println!(
        "resident memory: {before} KiB, {after} KiB after {RELOADS} reloads ({per_reload} KiB each)"
    );
    let gone = fixture
        .server
        .server_output()
        .matches("live: two is gone")
        .count();
    assert!(
        gone > RELOADS,
        "every replaced instance was dropped: {gone}"
    );

    drop((client, watcher));
    fixture.server.finish();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_that_does_not_stop_is_not_replaced() {
    let mut fixture = Fixture::new("live-plugin-stuck");
    fixture.server.teardown_timeout_secs = Some(2);
    let stuck = package("stuck", &fixture.editions);
    let one = package("one", &fixture.editions);
    fixture.install(&stuck);
    fixture.server.start();
    let mut client = fixture.connect("live-plugin-test").await;
    assert_eq!(edition(&mut client).await.unwrap(), "stuck");

    fixture.install(&one);
    for _ in 0..2 {
        let change = sync(&mut client, false).await;
        assert!(matches!(change, Change::NeedsRestart { .. }), "{change:?}");
    }
    let refused = edition(&mut client).await.unwrap_err();
    assert!(!refused.is_empty());
    assert!(
        running(&mut client)
            .await
            .iter()
            .all(|plugin| plugin.id != PLUGIN),
        "neither edition runs"
    );
    // Everything else still does.
    assert!(!running(&mut client).await.is_empty());
    drop(client);
    fixture.server.finish();
}
