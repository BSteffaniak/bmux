//! What a client's clipboard holds reaches the clipboard of its server when that is another one,
//! and only what may leave it.
//!
//! Client and server each have a clipboard of their own: a file behind `wl-copy` and `wl-paste`.
//! The client's side runs in a child process, whose environment names those programs.
#![cfg(all(target_os = "linux", feature = "bundled-plugin-clipboard"))]

#[allow(dead_code)] // Shared process/path fixture supports other integration targets too.
mod support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bmux_cli::attach::{
    NativeAttachEvent, NativeAttachHost, initialize_native_runtime_state, run_native_with_client,
};
use bmux_client::BmuxClient;
use bmux_config::{BmuxConfig, ConfigLoadOverrides, ConfigPaths};
use bmux_contexts_plugin_api::contexts_commands;
use bmux_error::{Context as _, Result, ensure};
use bmux_ipc::InvokeServiceKind;
use switchy_uuid::Uuid;

/// Set in the child process: the client's clipboard directory.
const CLIENT_CLIPBOARD: &str = "REMOTE_CLIPBOARD_SYNC_CLIENT";
const SHARED: &str = "held by both";
const SECRET: &str = "correct horse battery staple";
const COPIED: &str = "copied on the client";

/// One machine's clipboard.
#[derive(Clone)]
struct Clipboard(PathBuf);

impl Clipboard {
    fn create(root: &Path, holds: &str) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(root)?;
        let dir = root.display();
        for (name, does) in [
            (
                "wl-copy",
                format!(
                    "cat > '{dir}/new' && echo copy >> '{dir}/calls' && mv '{dir}/new' '{dir}/holds'"
                ),
            ),
            (
                "wl-paste",
                format!(
                    "case \"$*\" in *list-types*) echo text/plain; cat '{dir}/marks' 2>/dev/null; \
                     echo types >> '{dir}/calls'; exit 0;; *image*) exit 1;; esac\n\
                     cat '{dir}/holds' && echo paste >> '{dir}/calls'"
                ),
            ),
        ] {
            let program = root.join(name);
            std::fs::write(&program, format!("#!/bin/sh\n{does}\n"))?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
        }
        let clipboard = Self(root.to_owned());
        clipboard.hold(holds)?;
        Ok(clipboard)
    }

    fn hold(&self, text: &str) -> Result<()> {
        Ok(std::fs::write(self.0.join("holds"), text)?)
    }

    /// Mark what it holds as a password manager does.
    fn mark_secret(&self) -> Result<()> {
        let mark = "x-kde-passwordManagerHint\n";
        Ok(std::fs::write(self.0.join("marks"), mark)?)
    }

    fn unmark(&self) -> Result<()> {
        Ok(std::fs::remove_file(self.0.join("marks"))?)
    }

    fn holds(&self) -> String {
        std::fs::read_to_string(self.0.join("holds")).unwrap_or_default()
    }

    fn calls(&self, kind: &str) -> usize {
        let calls = std::fs::read_to_string(self.0.join("calls")).unwrap_or_default();
        calls.lines().filter(|call| *call == kind).count()
    }

    /// The environment in which this is the clipboard.
    fn environment(&self) -> Vec<(&'static str, OsString)> {
        let mut path = self.0.clone().into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        vec![
            ("PATH", path),
            ("BMUX_CLIPBOARD_BACKEND", "command".into()),
            ("WAYLAND_DISPLAY", "no-such-display".into()),
            ("DISPLAY", OsString::new()),
        ]
    }
}

async fn until(what: &str, mut holds: impl FnMut() -> bool) -> Result<()> {
    let end = Instant::now() + support::HANG_GUARD;
    while !holds() {
        ensure!(Instant::now() < end, "never happened: {what}");
        switchy_async::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

async fn connect(server: &support::ServerEnv) -> Result<BmuxClient> {
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(server.runtime_dir.join("server.sock"));
    let name = "remote-clipboard-sync";
    Ok(
        BmuxClient::connect_with_principal(&endpoint, support::HANG_GUARD, name, Uuid::new_v4())
            .await?,
    )
}

/// Attach a view, whose clipboard is synchronized as it connects, until `done`.
async fn attached(
    server: &support::ServerEnv,
    paths: &ConfigPaths,
    config: &BmuxConfig,
    target: &str,
    what: &str,
    done: impl FnMut() -> bool,
) -> Result<()> {
    let mut client = connect(server).await?;
    // As bterm does.
    client.require_service_contracts()?;
    let (handle, mut host) = NativeAttachHost::channel(100, 24, 1, |_delivery| Ok(()))?;
    host.set_config_paths(paths.clone());
    let watch = async {
        let result = until(what, done).await;
        // The view answers this once the synchronization it is in has ended.
        let _ = handle.try_send(NativeAttachEvent::Close);
        result
    };
    let (ended, result) = switchy_async::join!(
        run_native_with_client(client, target, config.clone(), host),
        watch,
    );
    result.with_context(|| format!("the view ended as {ended:?}"))?;
    ended?;
    Ok(())
}

/// All that is logged under `dir`.
fn logged(dir: &Path) -> Result<String> {
    let (mut everything, mut entries) = (String::new(), vec![dir.to_owned()]);
    while let Some(entry) = entries.pop() {
        // Links lead to files that are there, too.
        if entry.is_symlink() {
            continue;
        }
        if entry.is_dir() {
            for inside in std::fs::read_dir(entry)? {
                entries.push(inside?.path());
            }
            continue;
        }
        everything.push_str(&String::from_utf8_lossy(&std::fs::read(entry)?));
    }
    Ok(everything)
}

async fn exercise(runtime: bmux_cli::runtime_owner::RuntimeOwner, mine: Clipboard) -> Result<()> {
    let mut server = support::ServerEnv::new("remote-clipboard-sync");
    let theirs = Clipboard::create(&server.root().join("clipboard"), SHARED)?;
    server.variables.extend(theirs.environment());
    server.variables.push(("BMUX_LOG_LEVEL", "debug".into()));
    server.write_config(
        "[general]\ndefault_shell = \"/bin/sh\"\n[behavior]\nrestore_last_layout = false\npane_shell_integration = false\n",
    );
    server.start();
    let paths = ConfigPaths::new(
        server.config_dir.clone(),
        server.runtime_dir.clone(),
        server.data_dir.clone(),
        server.state_dir.clone(),
    );
    let config = BmuxConfig::load_isolated_with_paths_and_overrides(
        &paths,
        &ConfigLoadOverrides::default(),
    )?;
    initialize_native_runtime_state(&config, &paths, &runtime)?;
    let mut control = connect(&server).await?;
    let target = contexts_commands::client::create_context(
        &mut control,
        Some("tab".to_owned()),
        std::collections::BTreeMap::new(),
    )
    .await?
    .map_err(|error| bmux_error::err!("create tab: {error:?}"))?
    .session_id
    .context("a tab without a session")?
    .to_string();

    // The same text on both: the program that holds it on the server keeps it, as it may offer
    // it in more formats.
    let what = "the server's clipboard was compared";
    attached(&server, &paths, &config, &target, what, || {
        theirs.calls("paste") > 0
    })
    .await?;
    ensure!(theirs.calls("copy") == 0, "the same text was copied again");

    // What a password manager marked stays here, and is not even read.
    mine.hold(SECRET)?;
    mine.mark_secret()?;
    let (asked, read) = (mine.calls("types"), mine.calls("paste"));
    let what = "the client looked whether its clipboard is secret";
    attached(&server, &paths, &config, &target, what, || {
        mine.calls("types") > asked
    })
    .await?;
    ensure!(mine.calls("paste") == read, "a secret was read");
    mine.unmark()?;

    // Something else: the server takes the client's.
    mine.hold(COPIED)?;
    let what = "the client's text arrived at the server";
    attached(&server, &paths, &config, &target, what, || {
        theirs.holds() == COPIED
    })
    .await?;
    ensure!(theirs.calls("copy") == 1, "something else was copied, too");

    // A call that does not fit its service is refused, and the server's log says so once.
    let wrong = |interface| bmux_plugin_sdk::service_contract::encode(interface, &[7; 32], &[]);
    for (capability, interface, operation) in [
        ("bmux.clipboard.read", "clipboard-read/v1", "read_payload"),
        ("bmux.clipboard.read", "clipboard-read/v1", "read_payload"),
        ("bmux.clipboard.read", "clipboard-read/v1", "read_payload"),
        // Once this one is logged, all before it are.
        (
            "bmux.clipboard.remote_sync",
            "clipboard-location/v1",
            "locate",
        ),
    ] {
        let refused = control
            .invoke_service_raw(
                capability,
                InvokeServiceKind::Query,
                interface,
                operation,
                wrong(interface)?,
            )
            .await;
        ensure!(refused.is_err(), "another contract was accepted");
    }
    let refusals = |interface: &str| {
        let logs = logged(&server.log_dir).unwrap_or_default();
        logs.lines()
            .filter(|line| line.contains("service call refused") && line.contains(interface))
            .count()
    };
    until("the server logged what it refused", || {
        refusals("clipboard-location/v1") > 0
    })
    .await?;
    ensure!(refusals("clipboard-location/v1") == 1, "logged again");
    ensure!(refusals("clipboard-read/v1") == 1, "logged again");
    let everything = logged(&server.log_dir)?;
    ensure!(
        !everything.contains(SECRET) && !everything.contains(COPIED),
        "logged contents"
    );
    drop(control);
    server.finish();
    Ok(())
}

// Native plugin configuration is process-global: this test keeps its own integration binary.
#[test]
fn a_view_hands_over_only_what_its_server_lacks_and_is_no_secret() -> Result<()> {
    if let Some(mine) = std::env::var_os(CLIENT_CLIPBOARD) {
        let _ = switchy_log::set_global_default(switchy_log::registry::Registry::new(
            switchy_log::filter::Filter::new("debug"),
            vec![Box::new(switchy_log::fmt::FmtLayer::new(
                switchy_log::fmt::TestWriter,
            ))],
        ));
        return support::on_owned_runtime(2, |runtime| {
            exercise(runtime, Clipboard(PathBuf::from(mine)))
        });
    }
    let root = bmux_test_tmp::root().join(format!("remote-clipboard-{}", Uuid::new_v4().simple()));
    let mine = Clipboard::create(&root, SHARED)?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "--nocapture"])
        .arg("a_view_hands_over_only_what_its_server_lacks_and_is_no_secret")
        .env(CLIENT_CLIPBOARD, &root)
        .envs(mine.environment())
        .output()?;
    let said = support::combined_output(&output);
    std::fs::remove_dir_all(&root)?;
    ensure!(output.status.success(), "{said}");
    for text in [SHARED, SECRET, COPIED] {
        ensure!(
            !said.contains(text),
            "the view logged what the clipboard holds"
        );
    }
    // What it asked about the clipboards carried its contract.
    let unsent = said
        .lines()
        .find(|line| line.contains("service call not sent") && line.contains("clipboard"));
    ensure!(unsent.is_none(), "{unsent:?}");
    Ok(())
}
