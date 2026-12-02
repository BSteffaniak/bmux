//! A shipped plugin's backend loaded as a dynamic library by a real server.
//!
//! Packages the tabs plugin's backend straight from its crate, selects it
//! with a `plugins.sources` dynamic entry, starts an isolated server, and
//! checks that the server serves the dylib's providers (a typed command and a
//! typed query) and runs one of its plugin commands. Each suspends on host
//! calls the library makes through plug-rt, so a server that stops polling a
//! suspended dynamic operation, or blocks the runtime worker that must run
//! the library's host calls, hangs here.
#![cfg(unix)]
#[path = "support/packaging.rs"]
mod packaging;
#[allow(dead_code)] // Reuse isolated paths and binary selection only.
mod support;

use bmux_ipc::InvokeServiceKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Bounds one provider call: reaching it means the call hung.
const CALL_GUARD: Duration = support::HANG_GUARD;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

async fn invoke<Q: serde::Serialize, R: serde::de::DeserializeOwned>(
    client: &mut bmux_client::BmuxClient,
    server: &support::ServerEnv,
    (capability, kind, interface, operation): (&str, InvokeServiceKind, &str, &str),
    payload: &Q,
) -> R {
    let bytes = bmux_plugin_sdk::encode_service_message(payload).expect("encode request");
    let response = switchy_async::time::timeout(
        CALL_GUARD,
        client.invoke_service_raw(capability, kind, interface, operation, bytes),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{interface}/{operation} on the dynamic tabs backend never completed; root={}\n{}",
            server.root().display(),
            server.server_output()
        )
    })
    .unwrap_or_else(|error| panic!("{interface}/{operation}: {error}"));
    bmux_plugin_sdk::decode_service_message(&response).expect("decode response")
}

/// An isolated server environment whose config selects the tabs backend
/// packaged as a dynamic library, for the server and for CLI processes.
fn dynamic_tabs_env(label: &str) -> support::ServerEnv {
    let library = packaging::package_plugin_component(
        &workspace_root().join("plugins/tabs-plugin/Cargo.toml"),
        "backend-dylib-server-tabs",
        "backend",
    );
    let server = support::ServerEnv::new(label);
    let dir = server.root().join("plugins").join("bmux.tabs");
    std::fs::create_dir_all(&dir).expect("create plugin dir");
    let installed = dir.join(library.file_name().expect("library file name"));
    std::fs::copy(&library, &installed).expect("copy library");
    let manifest = dir.join("plugin.toml");
    std::fs::write(&manifest, packaging::sidecar(&installed)).expect("write sidecar");
    server.write_config(&format!(
        "[plugins.sources.\"bmux.tabs\"]\nsource = \"dynamic\"\nmanifest = {:?}\n",
        manifest.display().to_string()
    ));
    server
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_server_serves_a_dynamic_tabs_backend() {
    let mut server = dynamic_tabs_env("backend-dylib");
    server.start();

    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(server.runtime_dir.join("server.sock"));
    let mut client =
        bmux_client::BmuxClient::connect(&endpoint, Duration::from_secs(5), "backend-dylib-test")
            .await
            .expect("connect");

    // A typed command provider call.
    let created: Result<
        bmux_tabs_plugin_api::tabs_commands::TabAck,
        bmux_tabs_plugin_api::tabs_commands::TabError,
    > = invoke(
        &mut client,
        &server,
        (
            "bmux.tabs.write",
            InvokeServiceKind::Command,
            "tabs-commands",
            "new-tab",
        ),
        &bmux_tabs_plugin_api::tabs_commands::client::NewTabRequest {
            name: Some("from-dylib".into()),
        },
    )
    .await;
    let created = created.expect("new-tab on the dynamic backend");
    assert!(created.id.is_some(), "new-tab returns its tab: {created:?}");

    // A typed query provider call sees it.
    let tabs: Vec<bmux_tabs_plugin_api::tabs_state::TabEntry> = invoke(
        &mut client,
        &server,
        (
            "bmux.tabs.read",
            InvokeServiceKind::Query,
            "tabs-state",
            "list-tabs",
        ),
        &bmux_tabs_plugin_api::tabs_state::client::ListTabsRequest { session: None },
    )
    .await;
    assert!(
        tabs.iter().any(|tab| tab.name == "from-dylib"),
        "list-tabs shows the new tab: {tabs:?}"
    );

    // A plugin command the server runs on the dynamic backend, through the
    // core CLI bridge service an attach dispatches keybinding commands on.
    let ran: bmux_plugin_sdk::PluginCliCommandResponse = invoke(
        &mut client,
        &server,
        (
            bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY,
            InvokeServiceKind::Command,
            bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1,
            bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1,
        ),
        &bmux_plugin_sdk::PluginCliCommandRequest::new(
            "bmux.tabs".into(),
            "new-tab".into(),
            vec!["--name".into(), "by-command".into()],
        ),
    )
    .await;
    assert_eq!(ran.exit_code, 0, "the server ran new-tab: {ran:?}");
    let tabs: Vec<bmux_tabs_plugin_api::tabs_state::TabEntry> = invoke(
        &mut client,
        &server,
        (
            "bmux.tabs.read",
            InvokeServiceKind::Query,
            "tabs-state",
            "list-tabs",
        ),
        &bmux_tabs_plugin_api::tabs_state::client::ListTabsRequest { session: None },
    )
    .await;
    assert!(
        tabs.iter().any(|tab| tab.name == "by-command"),
        "the command's tab is served: {tabs:?}"
    );
    drop(client);
    server.finish();
}

/// A standalone CLI process supplies no event bus. A dynamic plugin learns
/// that exactly as a bundled one does (it gets no bus), so its command runs
/// and its instance deactivates cleanly: the process exits 0.
#[test]
fn a_cli_plugin_run_deactivates_a_dynamic_tabs_backend_cleanly() {
    let mut server = dynamic_tabs_env("backend-dylib-cli");
    server.start();
    let output = server.run(&["plugin", "run", "bmux.tabs", "list-tabs"]);
    let combined = support::combined_output(&output);
    assert!(
        output.status.success(),
        "plugin run on the dynamic tabs backend should exit 0: {combined}"
    );
    assert!(
        !combined.contains("cleanup"),
        "the dynamic instance should deactivate without cleanup: {combined}"
    );
    server.finish();
}
