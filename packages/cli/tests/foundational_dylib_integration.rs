//! The foundational plugins (permissions, sessions, contexts, clients, the
//! pane runtime) as dynamic libraries in a real server.
//!
//! Each test packages the plugins it names straight from their crates,
//! selects them with `plugins.sources` dynamic entries in an isolated
//! server's config, and checks the server serves them across the boundary.
//! Their contracts run bundled and as dylibs under `TestHost` in each
//! plugin's `tests/both_modes.rs`; here the host is the real one, with its
//! own extension points and host ports.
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

/// An isolated server whose config loads each `(crate directory, plugin id)`
/// in `plugins` from its packaged dynamic library.
fn dynamic_env(label: &str, plugins: &[(&str, &str)]) -> support::ServerEnv {
    dynamic_env_with(label, plugins, "")
}

/// [`dynamic_env`] with `config` ahead of the plugin sources.
fn dynamic_env_with(label: &str, plugins: &[(&str, &str)], config: &str) -> support::ServerEnv {
    let env = support::ServerEnv::new(label);
    let mut config = config.to_string();
    for (crate_dir, plugin_id) in plugins {
        let library = packaging::package_plugin_dylib(
            &workspace_root().join(crate_dir).join("Cargo.toml"),
            &format!("{label}-{plugin_id}"),
        );
        let dir = env.root().join("plugins").join(plugin_id);
        std::fs::create_dir_all(&dir).expect("create plugin dir");
        let installed = dir.join(library.file_name().expect("library file name"));
        std::fs::copy(&library, &installed).expect("copy library");
        let manifest = dir.join("plugin.toml");
        std::fs::write(&manifest, packaging::sidecar(&installed)).expect("write sidecar");
        config.push_str(&format!(
            "[plugins.sources.\"{plugin_id}\"]\nsource = \"dynamic\"\nmanifest = {:?}\n",
            manifest.display().to_string()
        ));
    }
    env.write_config(&config);
    env
}

/// Whether any server log under `dir` records loading `plugin_id` from its
/// dynamic library.
fn loaded_dynamic(dir: &Path, plugin_id: &str) -> bool {
    let marker = format!(r#"plugin_id="{plugin_id}" backend="dynamic""#);
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                return loaded_dynamic(&path, plugin_id);
            }
            std::fs::read_to_string(&path).is_ok_and(|log| {
                log.contains("server.startup.plugin.load.begin") && log.contains(&marker)
            })
        })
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
            "{interface}/{operation} never completed; root={}\n{}",
            server.root().display(),
            server.server_output()
        )
    })
    .unwrap_or_else(|error| panic!("{interface}/{operation}: {error}"));
    bmux_plugin_sdk::decode_service_message(&response).expect("decode response")
}

async fn connect(server: &support::ServerEnv, name: &str) -> bmux_client::BmuxClient {
    let endpoint = server.endpoint();
    bmux_client::BmuxClient::connect(&endpoint, Duration::from_secs(5), name)
        .await
        .expect("connect")
}

/// The server's remote access point reaches a dynamic permissions plugin's
/// contribution (the server would not start otherwise), and the owner's
/// remote roles round-trip through the library.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_server_serves_dynamic_permissions() {
    use bmux_permissions_plugin_api::remote_role_types::{RemoteRole, RemoteRoleAck};
    let mut server = dynamic_env(
        "foundational-permissions",
        &[("plugins/permissions-plugin", "bmux.permissions")],
    );
    server.start();
    let mut client = connect(&server, "foundational-permissions-test").await;
    let principal = switchy_uuid::Uuid::from_u128(0x5EB);
    let ack: RemoteRoleAck = invoke(
        &mut client,
        &server,
        (
            "bmux.permissions.write",
            InvokeServiceKind::Command,
            "remote-role-commands",
            "set-remote-role",
        ),
        &bmux_permissions_plugin_api::remote_role_commands::client::SetRemoteRoleRequest {
            principal_id: principal,
            role: RemoteRole::ViewOnly,
        },
    )
    .await;
    assert!(ack.ok, "set-remote-role on the dynamic permissions plugin");
    let role: Option<RemoteRole> = invoke(
        &mut client,
        &server,
        (
            "bmux.permissions.read",
            InvokeServiceKind::Query,
            "remote-role-state",
            "remote-role",
        ),
        &bmux_permissions_plugin_api::remote_role_state::client::RemoteRoleRequest {
            principal_id: principal,
        },
    )
    .await;
    assert_eq!(role, Some(RemoteRole::ViewOnly));
    assert!(
        loaded_dynamic(&server.log_dir, "bmux.permissions"),
        "the server loaded bmux.permissions from its dynamic library"
    );
    drop(client);
    server.finish();
}

/// Bound one call by [`CALL_GUARD`], naming it and the server's output when
/// it hangs or fails.
async fn guarded<T, E: std::fmt::Display>(
    server: &support::ServerEnv,
    what: &str,
    call: impl std::future::Future<Output = Result<T, E>>,
) -> T {
    switchy_async::time::timeout(CALL_GUARD, call)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{what} never completed; root={}\n{}",
                server.root().display(),
                server.server_output()
            )
        })
        .unwrap_or_else(|error| panic!("{what}: {error}\n{}", server.server_output()))
}

/// The sessions, contexts and clients plugins served as dynamic libraries
/// by a real server: creating a context reaches the sessions library and
/// the pane runtime, which records the session back in the sessions
/// library; each library answers from its own state, and the server's
/// connections point tells the clients library of the caller.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_server_serves_dynamic_sessions_contexts_and_clients() {
    use bmux_clients_plugin_api::clients_state;
    use bmux_contexts_plugin_api::{contexts_commands, contexts_state};
    use bmux_sessions_plugin_api::sessions_state;
    const PLUGINS: [(&str, &str); 3] = [
        ("plugins/sessions-plugin", "bmux.sessions"),
        ("plugins/contexts-plugin", "bmux.contexts"),
        ("plugins/clients-plugin", "bmux.clients"),
    ];
    let mut server = dynamic_env("foundational-domains", &PLUGINS);
    server.start();
    let mut client = connect(&server, "foundational-domains-test").await;

    let created = guarded(
        &server,
        "create-context",
        contexts_commands::client::create_context(
            &mut client,
            Some("dynamic".to_string()),
            std::collections::BTreeMap::new(),
        ),
    )
    .await
    .unwrap_or_else(|error| panic!("create-context refused: {error:?}"));
    let session_id = created
        .session_id
        .expect("a created context runs a session");

    let sessions = guarded(
        &server,
        "list-sessions",
        sessions_state::client::list_sessions(&mut client),
    )
    .await;
    assert!(
        sessions.iter().any(|session| session.id == session_id),
        "the sessions library recorded the context's session: {sessions:?}"
    );
    let contexts = guarded(
        &server,
        "list-contexts",
        contexts_state::client::list_contexts(&mut client),
    )
    .await;
    assert!(
        contexts
            .iter()
            .any(|context| context.id == created.id && context.name.as_deref() == Some("dynamic")),
        "the contexts library holds the created context: {contexts:?}"
    );
    let current = guarded(
        &server,
        "current-client",
        clients_state::client::current_client(&mut client),
    )
    .await
    .unwrap_or_else(|error| panic!("current-client refused: {error:?}"));
    let clients = guarded(
        &server,
        "list-clients",
        clients_state::client::list_clients(&mut client),
    )
    .await;
    assert!(
        clients.iter().any(|summary| summary.id == current.id),
        "the clients library learned of the connection: {clients:?}"
    );

    for (_, plugin_id) in PLUGINS {
        assert!(
            loaded_dynamic(&server.log_dir, plugin_id),
            "the server loaded {plugin_id} from its dynamic library"
        );
    }
    drop(client);
    // Retirement runs `bmux session kill-all`, which the CLI's own dynamic
    // sessions instance runs on the CLI's terminal through the host port.
    server.finish();
}

/// Poll `read` until the text it reads contains `text`, bounded by
/// [`CALL_GUARD`].
async fn wait_for_text<F>(
    server: &support::ServerEnv,
    client: &mut bmux_client::BmuxClient,
    what: &str,
    text: &str,
    mut read: F,
) where
    F: for<'a> FnMut(
        &'a mut bmux_client::BmuxClient,
    )
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + 'a>>,
{
    let deadline = std::time::Instant::now() + CALL_GUARD;
    let mut last = None;
    while std::time::Instant::now() < deadline {
        last = read(client).await;
        if last.as_deref().is_some_and(|shown| shown.contains(text)) {
            return;
        }
        switchy_async::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "{what} never showed {text:?} (last: {last:?}); root={}\n{}",
        server.root().display(),
        server.server_output()
    );
}

/// A new session's only pane, with `client` attached to it.
async fn attached_pane(
    server: &support::ServerEnv,
    client: &mut bmux_client::BmuxClient,
) -> (switchy_uuid::Uuid, switchy_uuid::Uuid) {
    use bmux_contexts_plugin_api::contexts_commands;
    use bmux_pane_runtime_plugin_api::attach_runtime_commands::{
        SessionSelector, client as attach,
    };
    use bmux_pane_runtime_plugin_api::pane_runtime_state::client as pane_state;
    // Creating a context starts its session's runtime in the library.
    let created = guarded(
        server,
        "create-context",
        contexts_commands::client::create_context(
            client,
            Some("dynamic-panes".to_string()),
            std::collections::BTreeMap::new(),
        ),
    )
    .await
    .unwrap_or_else(|error| panic!("create-context refused: {error:?}"));
    let session = created
        .session_id
        .expect("a created context runs a session");
    let pane = guarded(
        server,
        "list-panes",
        pane_state::list_panes(client, Some(session)),
    )
    .await
    .unwrap_or_else(|error| panic!("list-panes refused: {error:?}"))
    .panes[0]
        .id;

    let grant = guarded(
        server,
        "attach-session",
        attach::attach_session(
            client,
            SessionSelector {
                id: Some(session),
                name: None,
            },
            true,
        ),
    )
    .await
    .unwrap_or_else(|error| panic!("attach-session refused: {error:?}"));
    guarded(
        server,
        "attach-open",
        attach::attach_open(client, session, grant.token),
    )
    .await
    .unwrap_or_else(|error| panic!("attach-open refused: {error:?}"));
    (session, pane)
}

/// A program that asked hears of the pane's colors once they stay: a task of the library's own
/// waits for that, which only runs on the runtime the host lends it.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dynamic_pane_runtime_tells_programs_the_colors_once_they_stay() {
    use bmux_pane_runtime_plugin_api::attach_runtime_commands::client as attach;
    use bmux_pane_runtime_plugin_api::attach_terminal_colors_v1::{
        TerminalColors, client as colors,
    };
    use bmux_pane_runtime_plugin_api::pane_runtime_commands::client as panes;
    use bmux_pane_runtime_plugin_api::pane_runtime_state::client as pane_state;
    let mut server = dynamic_env_with(
        "foundational-pane-colors",
        &[("plugins/pane-runtime-plugin", "bmux.pane_runtime")],
        "[general]\ndefault_shell = '/bin/sh'\n",
    );
    server.start();
    let mut client = connect(&server, "foundational-pane-colors-test").await;
    let (session, pane) = attached_pane(&server, &mut client).await;
    // The pane goes by the colors of the client that uses its session: one with a view of it.
    guarded(
        &server,
        "attach-set-viewport",
        attach::attach_set_viewport(&mut client, session, 100, 30, 0, 0, 0, 0, 8, 16),
    )
    .await
    .unwrap_or_else(|error| panic!("attach-set-viewport refused: {error:?}"));
    // The shell puts "ready" together: the terminal shows the typed line before the program
    // runs, and colors that change before the program asks are no news to it.
    let program = b"stty -icanon -echo; printf '\\033[?2031h%s' rea''dy; exec cat -v\n".to_vec();
    guarded(
        &server,
        "pane-direct-input",
        panes::pane_direct_input(&mut client, session, pane, program),
    )
    .await
    .unwrap_or_else(|error| panic!("pane-direct-input refused: {error:?}"));
    // What `cat -v` shows of the news: 2 is light, 1 is dark.
    for (background, shown) in [
        (None, "ready"),
        (Some("#fafaf0"), "^[[?997;2n"),
        (Some("#101018"), "^[[?997;1n"),
    ] {
        if let Some(background) = background {
            let shown_in = TerminalColors {
                foreground: None,
                background: Some(background.to_owned()),
                cursor: None,
                palette: Vec::new(),
                chosen: true,
            };
            guarded(
                &server,
                "report-colors",
                colors::report_colors(&mut client, shown_in),
            )
            .await
            .unwrap_or_else(|error| panic!("report-colors refused: {error:?}"));
        }
        wait_for_text(&server, &mut client, "pane screen", shown, |client| {
            Box::pin(async move {
                pane_state::pane_screen_text(client, session, pane)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(|screen| screen.text)
            })
        })
        .await;
    }
    let loaded = loaded_dynamic(&server.log_dir, "bmux.pane_runtime");
    assert!(loaded, "the server did not load the library");
    server.finish();
}

/// The pane runtime served as a dynamic library by a real server: creating a
/// context starts its session's program in the library, input sent to the
/// attached pane reaches it, and a program's session runs a program whose
/// output the library's screen shows and which reads the input it is sent.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_server_runs_panes_through_a_dynamic_pane_runtime() {
    use bmux_pane_runtime_plugin_api::pane_runtime_commands::client as panes;
    use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
        TerminalProgramOptions, client as programs,
    };
    use bmux_pane_runtime_plugin_api::pane_runtime_state::client as pane_state;
    const PLUGINS: [(&str, &str); 1] = [("plugins/pane-runtime-plugin", "bmux.pane_runtime")];
    let mut server = dynamic_env_with(
        "foundational-pane-runtime",
        &PLUGINS,
        "[general]\ndefault_shell = '/bin/cat'\n",
    );
    server.start();
    let mut client = connect(&server, "foundational-pane-runtime-test").await;

    let (session, pane) = attached_pane(&server, &mut client).await;
    guarded(
        &server,
        "pane-direct-input",
        panes::pane_direct_input(&mut client, session, pane, b"typed into a pane\n".to_vec()),
    )
    .await
    .unwrap_or_else(|error| panic!("pane-direct-input refused: {error:?}"));
    wait_for_text(
        &server,
        &mut client,
        "pane screen",
        "typed into a pane",
        |client| {
            Box::pin(async move {
                pane_state::pane_screen_text(client, session, pane)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(|screen| screen.text)
            })
        },
    )
    .await;

    // A program's session runs the program; its output reaches the screen,
    // and input sent to it reaches it.
    let execution = guarded(
        &server,
        "new-program-session",
        programs::new_program_session(
            &mut client,
            Some("dynamic-program".into()),
            TerminalProgramOptions {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "echo program-started; exec cat".into()],
                cwd: None,
                env: std::collections::BTreeMap::new(),
                cols: 80,
                rows: 24,
            },
        ),
    )
    .await
    .unwrap_or_else(|error| panic!("new-program-session refused: {error:?}"));
    for (sent, shown) in [
        (None, "program-started"),
        (Some(b"sent to a program\r".to_vec()), "sent to a program"),
    ] {
        if let Some(data) = sent {
            guarded(
                &server,
                "send",
                programs::send(&mut client, execution.clone(), data),
            )
            .await
            .unwrap_or_else(|error| panic!("send refused: {error:?}"));
        }
        let reference = execution.clone();
        wait_for_text(
            &server,
            &mut client,
            "program screen",
            shown,
            move |client| {
                let reference = reference.clone();
                Box::pin(async move {
                    programs::screen(client, reference)
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .map(|screen| screen.text)
                })
            },
        )
        .await;
    }
    let status = guarded(
        &server,
        "terminate",
        programs::terminate(&mut client, execution.clone(), 1_000),
    )
    .await
    .unwrap_or_else(|error| panic!("terminate refused: {error:?}"));
    assert!(status.cleanup_complete, "{status:?}");

    assert!(
        loaded_dynamic(&server.log_dir, "bmux.pane_runtime"),
        "the server loaded bmux.pane_runtime from its dynamic library"
    );
    drop(client);
    server.finish();
}
