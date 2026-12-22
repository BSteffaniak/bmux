//! The pane runtime's core services, run in both packaging modes by
//! `TestHost`: a session's runtime starts a shell, a program's session runs
//! the program, its screen shows what it printed, input reaches it, and it
//! stops when terminated. Tasks, timers and blocking work run on plug-rt, so
//! the same code runs bundled and inside a dynamic library.
#![cfg(unix)]

use bmux_pane_runtime_plugin_api::pane_runtime_commands;
use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
    self as execution, TerminalExecutionRef, TerminalProgramOptions,
};
use bmux_pane_runtime_plugin_api::pane_runtime_state;
use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost};
use std::time::Duration;

fn domain<T, E: std::fmt::Debug>(result: Result<T, E>) -> author::Result<T> {
    result.map_err(|error| author::Error::failed(format!("{error:?}")))
}

fn terminal_settings() -> bmux_toml::Value {
    bmux_toml::from_str("[terminal]\nshell = \"/bin/sh\"\n").expect("terminal settings")
}

/// Poll the execution's screen until it shows `text`.
async fn screen_shows(
    client: &execution::v1::Client,
    reference: &TerminalExecutionRef,
    text: &str,
) -> author::Result<String> {
    let deadline = std::time::Instant::now() + bmux_test_support::wait::HANG_GUARD;
    loop {
        let screen = domain(client.screen(reference.clone()).await?)?;
        if screen.text.contains(text) {
            return Ok(screen.text);
        }
        if std::time::Instant::now() >= deadline {
            return Err(author::Error::failed(format!(
                "screen never showed {text:?}: {:?}",
                screen.text
            )));
        }
        switchy_async::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .settings("bmux.pane_runtime", terminal_settings())
        .load(bmux_sessions_plugin::plugin_crate())
        .await?
        .load(bmux_pane_runtime_plugin::plugin_crate())
        .await?
        .start()
        .await?;
    let commands = host.remote::<pane_runtime_commands::v1::Client>();
    let state = host.remote::<pane_runtime_state::v1::Client>();
    let programs = host.remote::<execution::v1::Client>();

    // A session's runtime starts with one pane running the shell.
    let session = domain(
        commands
            .new_session_with_runtime(Some("both-modes".into()))
            .await?,
    )?
    .session_id;
    let panes = domain(state.list_panes(Some(session)).await?)?;
    assert_eq!(panes.panes.len(), 1, "{mode:?}: one pane");

    // The padding commands select the session through the sessions plugin
    // (awaited host calls) and change the pane's runtime override.
    let selector = session.to_string();
    host.command(
        "bmux.pane_runtime",
        "pane-padding-set",
        &["--session", &selector, "--left", "2"],
    )
    .await?;
    let padding = domain(state.pane_padding(session, None).await?)?;
    assert_eq!(padding.effective.left, 2, "{mode:?}: {padding:?}");
    assert_eq!(padding.source, "runtime_override", "{mode:?}: {padding:?}");
    host.command(
        "bmux.pane_runtime",
        "pane-padding-show",
        &["--session", &selector],
    )
    .await?;
    host.command(
        "bmux.pane_runtime",
        "pane-padding-reset",
        &["--session", &selector],
    )
    .await?;
    let padding = domain(state.pane_padding(session, None).await?)?;
    assert_ne!(padding.source, "runtime_override", "{mode:?}: {padding:?}");

    // A program's session runs the program; its output reaches the screen.
    let reference = domain(
        programs
            .new_program_session(
                Some("cat".into()),
                TerminalProgramOptions {
                    // From PATH: not every system has /bin/cat (NixOS has no /bin
                    // beyond /bin/sh).
                    program: cat_on_path(),
                    args: Vec::new(),
                    cwd: None,
                    env: std::collections::BTreeMap::new(),
                    cols: 80,
                    rows: 24,
                },
            )
            .await?,
    )?;
    // Input reaches it: `cat` echoes what it reads.
    domain(
        programs
            .send(reference.clone(), b"hello from both modes\r".to_vec())
            .await?,
    )?;
    screen_shows(&programs, &reference, "hello from both modes").await?;

    // It stops when terminated, and its cleanup is acknowledged.
    let status = domain(programs.terminate(reference.clone(), 1_000).await?)?;
    assert!(status.cleanup_complete, "{mode:?}: {status:?}");
    // The host's release phase (`bmux.host.lifecycle/v1`) releases every
    // pane before the plugin deactivates.
    host.shutdown().await
}

/// The absolute path of `cat` on this system's PATH.
fn cat_on_path() -> String {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|directory| directory.join("cat"))
        .find(|candidate| candidate.is_file())
        .expect("cat is on PATH")
        .to_string_lossy()
        .into_owned()
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn pane_runtime_contract_bundled() {
    contract(Mode::Bundled).await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn pane_runtime_contract_dylib() {
    contract(Mode::Dylib).await.unwrap();
}
