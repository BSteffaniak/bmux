//! Saved sessions, restored by the plugins that own them: one that cannot be
//! restored does not keep the others from it, and a restore into a running
//! server brings back what is missing and leaves what runs as it is.
//!
//! Not in simulator builds: every session runs a real shell.
#![cfg(all(unix, not(feature = "simulator")))]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bmux_attach_token_state::{AttachGrant, AttachTokenValidationError, AttachTokens};
use bmux_clients_plugin_api::clients_state;
use bmux_contexts_plugin_api::contexts_commands;
use bmux_pane_runtime_plugin_api::pane_runtime_state;
use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost};
use bmux_session_models::SessionId;
use bmux_sessions_plugin_api::{sessions_commands, sessions_state};
use bmux_snapshot_plugin::{CombinedSnapshotEnvelope, SNAPSHOT_FILE_NAME};
use bmux_snapshot_plugin_api::session_sections::{
    PANE_RUNTIME_SECTION_ID, SESSIONS_SECTION_ID, Torn, saved_sessions,
};
use bmux_snapshot_plugin_api::snapshot_types::{SnapshotError, SnapshotStatusPayload};
use bmux_snapshot_plugin_api::{snapshot_commands, snapshot_state};
use bmux_tabs_plugin_api::tabs_state;
use serde_json::{Value, json};
use switchy_uuid::Uuid;

const CLIENT: Uuid = Uuid::from_u128(77);

fn domain<T, E: std::fmt::Debug>(result: Result<T, E>) -> author::Result<T> {
    result.map_err(|error| author::Error::failed(format!("{error:?}")))
}

/// A fresh installation data directory, kept across host restarts.
fn data_dir() -> switchy_fs::standard::temp_dir::TempDir {
    std::env::var_os("BMUX_TEST_TMP_ROOT").map_or_else(
        || switchy_fs::standard::temp_dir::tempdir().unwrap(),
        |root| {
            std::fs::create_dir_all(&root).unwrap();
            switchy_fs::standard::temp_dir::tempdir_in(root).unwrap()
        },
    )
}

/// The attach tokens of a server nobody attaches a terminal to; ending a
/// session clears its tokens.
struct NoTokens;

impl AttachTokens for NoTokens {
    fn issue(&self, _: SessionId) -> AttachGrant {
        unreachable!("no terminal attaches")
    }

    fn consume(&self, _: SessionId, _: Uuid) -> Result<(), AttachTokenValidationError> {
        Err(AttachTokenValidationError::NotFound)
    }

    fn remove_for_session(&self, _: SessionId) {}
}

/// A started server's plugins on `data_dir`, with one client connected.
async fn host(data_dir: &Path) -> author::Result<TestHost> {
    let mut host = TestHost::in_data_dir(Mode::Bundled, data_dir.to_path_buf())
        .settings(
            "bmux.pane_runtime",
            bmux_toml::from_str("[terminal]\nshell = \"/bin/sh\"\n").unwrap(),
        )
        .host_port(Arc::new(|_scope, capabilities| {
            bmux_attach_token_state::offer(capabilities, Arc::new(NoTokens)).map_err(|error| {
                bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: error.message,
                }
            })
        }));
    for plugin in [
        bmux_sessions_plugin::plugin_crate(),
        bmux_contexts_plugin::plugin_crate(),
        bmux_clients_plugin::plugin_crate(),
        bmux_snapshot_plugin::plugin_crate(),
        bmux_pane_runtime_plugin::plugin_crate(),
        bmux_workspaces_plugin::plugin_crate(),
        bmux_tabs_plugin::plugin_crate(),
    ] {
        host = host.load(plugin).await?;
    }
    let host = host.start().await?;
    host.connect(CLIENT, Uuid::from_u128(1)).await?;
    Ok(host)
}

fn snapshot_file(data_dir: &Path) -> PathBuf {
    data_dir.join("runtime").join(SNAPSHOT_FILE_NAME)
}

/// The files beside the snapshot whose name contains `label`.
fn kept(data_dir: &Path, label: &str) -> Vec<PathBuf> {
    std::fs::read_dir(data_dir.join("runtime"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_str().unwrap().contains(label))
        .collect()
}

fn read(path: &Path) -> CombinedSnapshotEnvelope {
    let envelope: CombinedSnapshotEnvelope =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    envelope.validate().unwrap();
    envelope
}

/// A tab with a session of its own; the session's id.
async fn create(host: &TestHost, name: &str) -> author::Result<Uuid> {
    let created = host
        .remote_as_client::<contexts_commands::v1::Client>(CLIENT)
        .create_context(Some(name.into()), std::collections::BTreeMap::new())
        .await?;
    Ok(domain(created)?.session_id.unwrap())
}

async fn sessions(host: &TestHost) -> author::Result<Vec<String>> {
    let mut names: Vec<String> = host
        .remote::<sessions_state::v1::Client>()
        .list_sessions()
        .await?
        .into_iter()
        .map(|session| session.name.unwrap())
        .collect();
    names.sort();
    Ok(names)
}

async fn tabs(host: &TestHost) -> author::Result<Vec<String>> {
    let tabs = host
        .remote_as_client::<tabs_state::v1::Client>(CLIENT)
        .list_tabs(None)
        .await?;
    let mut names: Vec<String> = tabs.into_iter().map(|tab| tab.name).collect();
    names.sort();
    Ok(names)
}

/// The sessions whose panes run a program, and the programs' ids.
async fn programs(host: &TestHost) -> author::Result<Vec<(Uuid, u32)>> {
    let panes = host
        .remote::<pane_runtime_state::v1::Client>()
        .list_pane_processes()
        .await?;
    let mut programs: Vec<_> = domain(panes)?
        .panes
        .into_iter()
        .filter_map(|pane| Some((pane.session_id, pane.pid?)))
        .collect();
    programs.sort_unstable();
    Ok(programs)
}

/// The same once `count` of them run: a restored program is started beside the
/// start of the server.
async fn started_programs(host: &TestHost, count: usize) -> author::Result<Vec<(Uuid, u32)>> {
    for _ in 0..1000 {
        let running = programs(host).await?;
        if running.len() >= count {
            return Ok(running);
        }
        switchy_async::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    programs(host).await
}

async fn pane_ids(host: &TestHost, session: Uuid) -> author::Result<Vec<Uuid>> {
    let panes = host
        .remote::<pane_runtime_state::v1::Client>()
        .list_panes(Some(session))
        .await?;
    Ok(domain(panes)?.panes.iter().map(|pane| pane.id).collect())
}

async fn status(host: &TestHost) -> author::Result<SnapshotStatusPayload> {
    domain(host.remote::<snapshot_state::v1::Client>().status().await?)
}

async fn save(host: &TestHost) -> author::Result<()> {
    let saved = host
        .remote::<snapshot_commands::v2::Client>()
        .save_now()
        .await?;
    domain(saved).map(|_| ())
}

async fn kill(host: &TestHost, session: Uuid) -> author::Result<()> {
    let killed = host
        .remote_as_client::<sessions_commands::v1::Client>(CLIENT)
        .kill_session(
            sessions_state::SessionSelector {
                id: Some(session),
                name: None,
            },
            true,
        )
        .await?;
    domain(killed).map(|_| ())
}

/// `restore --yes`, which is to restore all there is to.
async fn restore(host: &TestHost) -> author::Result<()> {
    let restored = host
        .remote::<snapshot_commands::v2::Client>()
        .restore_apply()
        .await?;
    assert_eq!(domain(restored)?.failed_plugins, 0);
    Ok(())
}

/// `restore --yes`, which is to fail: with what.
async fn failed_restore(host: &TestHost) -> author::Result<String> {
    match host
        .remote::<snapshot_commands::v2::Client>()
        .restore_apply()
        .await?
    {
        Err(SnapshotError::Failed { code, message }) if code == "restore_failed" => Ok(message),
        other => Err(author::Error::failed(format!("restored: {other:?}"))),
    }
}

/// Change section `id` of the snapshot at `path`.
fn edit(path: &Path, id: &str, change: impl Fn(&mut Value)) {
    let mut envelope = read(path);
    let section = envelope
        .sections
        .iter_mut()
        .find(|section| section.id == id)
        .unwrap();
    let mut value: Value = serde_json::from_slice(&section.bytes).unwrap();
    change(&mut value);
    section.bytes = serde_json::to_vec(&value).unwrap();
    let envelope = CombinedSnapshotEnvelope::build(envelope.sections).unwrap();
    std::fs::write(path, serde_json::to_vec(&envelope).unwrap()).unwrap();
}

/// Three saved sessions, the middle one damaged by `damage` (given the
/// snapshot's path and the session's id): the others are restored, the
/// damaged one is kept and named with `reason`, and saving goes on.
async fn one_bad_session(damage: fn(&Path, Uuid), reason: &str) -> author::Result<()> {
    let dir = data_dir();
    let path = snapshot_file(dir.path());
    let host = host(dir.path()).await?;
    let mut ids = Vec::new();
    for name in ["one", "two", "three"] {
        ids.push((create(&host, name).await?, name));
    }
    // Sessions are saved, and restored, in the order of their ids.
    ids.sort_unstable();
    let [(first, first_name), (bad, bad_name), (last, last_name)] = ids[..] else {
        unreachable!("three sessions");
    };
    let panes = (pane_ids(&host, first).await?, pane_ids(&host, last).await?);
    let ran: Vec<Uuid> = programs(&host)
        .await?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ran, [first, bad, last]);
    host.shutdown().await?;
    damage(&path, bad);
    let damaged = read(&path);

    let host = self::host(dir.path()).await?;
    let mut good = [first_name, last_name];
    good.sort_unstable();
    assert_eq!(sessions(&host).await?, good, "{reason}");
    assert_eq!(
        tabs(&host).await?,
        good,
        "{reason}: its tab would open nothing"
    );
    let run: Vec<Uuid> = started_programs(&host, 2)
        .await?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(run, [first, last], "{reason}");
    assert_eq!(
        (pane_ids(&host, first).await?, pane_ids(&host, last).await?),
        panes
    );

    // It says what is missing, why, and where it is.
    let copies = kept(dir.path(), ".unrestored-");
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(read(&copies[0]), damaged);
    let error = status(&host).await?.last_restore_error.unwrap();
    // A session with no readable name left has none.
    let named = damaged
        .sections
        .iter()
        .find(|section| section.id == SESSIONS_SECTION_ID)
        .is_some_and(|records| {
            serde_json::from_slice::<Value>(&records.bytes)
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .any(|record| record["id"] == json!(bad) && record["name"].is_string())
        });
    for part in [
        bad.to_string().as_str(),
        reason,
        copies[0].to_str().unwrap(),
        if named { bad_name } else { "" },
    ] {
        assert!(error.contains(part), "{part} in {error}");
    }

    // Later work is saved, by request and when the server stops.
    create(&host, "later").await?;
    save(&host).await?;
    create(&host, "last").await?;
    host.shutdown().await?;
    let saved = read(&path);
    assert!(Torn::between(&saved.sections).is_empty());
    let mut names: Vec<String> = saved_sessions(&saved.sections)
        .unwrap()
        .unwrap()
        .into_iter()
        .filter_map(|(_, name)| name)
        .collect();
    names.sort();
    let mut expected = vec![first_name, last_name, "later", "last"];
    expected.sort_unstable();
    assert_eq!(names, expected);
    assert_eq!(read(&copies[0]), damaged, "the copy stays as it is");
    Ok(())
}

fn edit_panes(path: &Path, id: Uuid, change: impl Fn(&mut Value)) {
    edit(path, PANE_RUNTIME_SECTION_ID, |panes| {
        let entry = panes["sessions"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["session_id"] == json!(id))
            .unwrap();
        change(entry);
    });
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_without_panes_does_not_stop_the_others() {
    let damage = |path: &Path, id| edit_panes(path, id, |entry| entry["panes"] = json!([]));
    one_bad_session(damage, "without panes").await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_with_a_broken_layout_does_not_stop_the_others() {
    let damage = |path: &Path, id| {
        edit_panes(path, id, |entry| {
            entry["layout_root"] = json!({ "kind": "leaf", "pane_id": Uuid::from_u128(9) });
        });
    };
    one_bad_session(damage, "layout").await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_session_does_not_stop_the_others() {
    let damage = |path: &Path, id| edit_panes(path, id, |entry| entry["panes"] = json!("?"));
    one_bad_session(damage, "cannot be read").await.unwrap();
}

/// Not even its record can be read.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_record_does_not_stop_the_others() {
    let damage = |path: &Path, id: Uuid| {
        edit(path, SESSIONS_SECTION_ID, |sessions| {
            let record = sessions
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|session| session["id"] == json!(id))
                .unwrap();
            record["name"] = json!(5);
        });
    };
    one_bad_session(damage, "its record cannot be read")
        .await
        .unwrap();
}

/// What a session killed while the sections were collected used to leave.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn panes_without_their_session_do_not_stop_the_others() {
    let damage = |path: &Path, id: Uuid| {
        edit(path, SESSIONS_SECTION_ID, |sessions| {
            sessions
                .as_array_mut()
                .unwrap()
                .retain(|session| session["id"] != json!(id));
        });
    };
    one_bad_session(damage, "without the session itself")
        .await
        .unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_saved_without_its_panes_does_not_stop_the_others() {
    let damage = |path: &Path, id: Uuid| {
        edit(path, PANE_RUNTIME_SECTION_ID, |panes| {
            panes["sessions"]
                .as_array_mut()
                .unwrap()
                .retain(|entry| entry["session_id"] != json!(id));
        });
    };
    one_bad_session(damage, "without its panes").await.unwrap();
}

/// The session the connected client looks at.
async fn selected(host: &TestHost) -> author::Result<Option<Uuid>> {
    let clients = host
        .remote::<clients_state::v1::Client>()
        .list_clients()
        .await?;
    let client = clients.iter().find(|client| client.id == CLIENT);
    Ok(client.expect("it is connected").selected_session_id)
}

async fn live_restore() -> author::Result<()> {
    let dir = data_dir();
    let path = snapshot_file(dir.path());
    let host = host(dir.path()).await?;
    let running = create(&host, "running").await?;
    save(&host).await?;
    let copy = std::fs::read(&path).unwrap();
    let extra = create(&host, "extra").await?;
    let panes = (
        pane_ids(&host, running).await?,
        pane_ids(&host, extra).await?,
    );

    let ran = programs(&host).await?;
    assert_eq!(ran.len(), 2, "{ran:?}");
    let looks_at = selected(&host).await?;

    // Nothing is missing, so nothing changes: also not the one the file does
    // not have.
    std::fs::write(&path, &copy).unwrap();
    restore(&host).await?;
    assert_eq!(sessions(&host).await?, ["extra", "running"]);
    assert_eq!(tabs(&host).await?, ["extra", "running"]);
    assert_eq!(
        (
            pane_ids(&host, running).await?,
            pane_ids(&host, extra).await?
        ),
        panes
    );
    assert_eq!(programs(&host).await?, ran);
    assert_eq!(selected(&host).await?, looks_at);
    save(&host).await?;
    assert_eq!(
        saved_sessions(&read(&path).sections)
            .unwrap()
            .unwrap()
            .len(),
        2
    );

    // The one that ended comes back beside the one that runs.
    kill(&host, running).await?;
    let left = programs(&host).await?;
    assert_eq!(left.len(), 1, "{left:?}");
    std::fs::write(&path, &copy).unwrap();
    restore(&host).await?;
    assert_eq!(sessions(&host).await?, ["extra", "running"]);
    assert_eq!(tabs(&host).await?, ["extra", "running"]);
    assert_eq!(
        (
            pane_ids(&host, running).await?,
            pane_ids(&host, extra).await?
        ),
        panes
    );
    let run = started_programs(&host, 2).await?;
    assert_eq!(run.len(), 2, "{run:?}");
    assert!(run.contains(&left[0]), "{left:?} goes on: {run:?}");
    save(&host).await?;

    for id in [running, extra] {
        kill(&host, id).await?;
    }
    assert_eq!(sessions(&host).await?, [""; 0]);
    assert_eq!(programs(&host).await?, []);

    // A file that cannot be read is moved out of the way of saving.
    std::fs::write(&path, b"not a snapshot").unwrap();
    let unreadable = failed_restore(&host).await?;
    let aside = kept(dir.path(), ".unreadable-");
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert!(
        unreadable.contains(aside[0].to_str().unwrap()),
        "{unreadable}"
    );
    assert_eq!(std::fs::read(&aside[0]).unwrap(), b"not a snapshot");
    save(&host).await?;

    // One whose sections a plugin rejects changes nothing, and is kept.
    std::fs::write(&path, &copy).unwrap();
    edit_panes(&path, running, |entry| entry["panes"] = json!([]));
    let rejected = failed_restore(&host).await?;
    assert!(rejected.contains("without panes"), "{rejected}");
    let kept = kept(dir.path(), ".unrestored-");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(rejected.contains(kept[0].to_str().unwrap()), "{rejected}");
    assert_eq!(read(&kept[0]), read(&path));
    assert_eq!(sessions(&host).await?, [""; 0]);
    assert_eq!(programs(&host).await?, []);
    save(&host).await?;

    // With nothing running, the copy is restored; the client stays.
    std::fs::write(&path, &copy).unwrap();
    restore(&host).await?;
    assert_eq!(sessions(&host).await?, ["running"]);
    assert_eq!(tabs(&host).await?, ["running"]);
    assert_eq!(pane_ids(&host, running).await?, panes.0);
    let run = started_programs(&host, 1).await?;
    assert_eq!(run.len(), 1, "{run:?}");
    assert_eq!(run[0].0, running);
    selected(&host).await?;
    create(&host, "later").await?;
    host.shutdown().await?;
    assert_eq!(
        saved_sessions(&read(&path).sections)
            .unwrap()
            .unwrap()
            .len(),
        2
    );
    Ok(())
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_restore_brings_back_what_is_missing() {
    live_restore().await.unwrap();
}
