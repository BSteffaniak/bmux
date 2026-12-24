use super::*;
use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_sdk::rt::io::{HostIo, HostIoSet};
use switchy_fs::standard::temp_dir::{TempDir, tempdir};

/// Run `work` with the host IO this plugin declares.
async fn granted<T>(work: impl Future<Output = T>) -> T {
    BackgroundTasks::new()
        .with_host_io(HostIoSet::NONE.with(HostIo::Process))
        .scoped(work)
        .await
}

/// A `boat` that logs its arguments and answers from `script`.
fn fake(script: &str) -> (Boat, TempDir) {
    let directory = tempdir().unwrap();
    let program = directory.path().join("boat");
    let log = directory.path().join("log");
    let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\n{script}\n", log.display());
    // Written by another process: a child that some other test starts meanwhile
    // would inherit the open file, and Linux runs no program open for writing.
    let written = std::process::Command::new("sh")
        .args(["-c", r#"printf %s "$1" >"$0" && chmod 755 "$0""#])
        .arg(&program)
        .arg(script)
        .status();
    assert!(written.unwrap().success());
    (Boat { program }, directory)
}

fn calls(directory: &TempDir) -> Vec<String> {
    std::fs::read_to_string(directory.path().join("log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

const INFO: &str = r#"
case "$1" in
info) case "$2" in
  bx_mine) echo '{"sandbox":{"id":"bx_mine","name":"work","state":"idle","hydrated":true,"archiveAfter":"2026-12-24T00:14:26.369Z","type":"small","labels":{"machine":"managed"}}}';;
  bx_copy) echo '{"sandbox":{"id":"bx_copy","name":"copy","state":"idle","hydrated":false,"labels":{"machine":"managed"}}}';;
  bx_other) echo '{"sandbox":{"id":"bx_other","name":"personal","state":"idle","labels":{}}}';;
  *) echo '{"code":"not_found","error":"not found (404)","event":"error","status":404}'; exit 1;;
  esac;;
new) echo '{"event":"created","id":"bx_mine","ttlSeconds":60}'; echo '{"event":"ready","id":"bx_mine"}';;
fork) echo '{"sandbox":{"id":"bx_copy"}}';;
*) echo '{}';;
esac"#;

fn request(copy_of: Option<&str>) -> CreateRequest {
    CreateRequest {
        name: "work".into(),
        copy_of: copy_of.map(str::to_owned),
        size: None,
        lifetime_seconds: 60,
    }
}

#[switchy_async::test]
async fn a_new_machine_is_labelled_and_carries_no_account_secrets() {
    let (boat, directory) = fake(INFO);
    let machine = granted(boat.create(&request(None))).await.unwrap();
    assert_eq!(machine.name, "work");
    assert_eq!(machine.state, MachineState::Running);
    assert_eq!(machine.stops_at, Some(1_798_071_266));
    assert_eq!(
        calls(&directory)[0],
        "new --count 1 --name work --no-env --ttl 60 --label machine=managed --json"
    );
}

#[switchy_async::test]
async fn a_copy_is_named_and_starts_until_its_disk_has_arrived() {
    let (boat, directory) = fake(INFO);
    let machine = granted(boat.create(&request(Some("bx_mine"))))
        .await
        .unwrap();
    assert_eq!(machine.state, MachineState::Starting);
    let calls = calls(&directory);
    assert_eq!(
        calls[1],
        "fork bx_mine --no-env --ttl 60 --label machine=managed --json"
    );
    assert_eq!(calls[2], "rename bx_copy work --json");
}

#[switchy_async::test]
async fn sandboxes_made_elsewhere_are_never_touched() {
    let (boat, directory) = fake(INFO);
    granted(async {
        for id in ["bx_other", "self", "--all", "bx_"] {
            assert_eq!(boat.stop(id).await, Err(MachineError::NotFound));
            assert_eq!(boat.reach(id, false).await, Err(MachineError::NotFound));
            assert_eq!(boat.delete(id).await, Ok(()));
            let copy = boat.create(&request(Some(id))).await;
            assert_eq!(copy, Err(MachineError::NotFound));
        }
    })
    .await;
    assert!(
        calls(&directory)
            .iter()
            .all(|call| call == "info bx_other --json")
    );
}

#[switchy_async::test]
async fn deleting_and_reaching_name_the_machine() {
    let (boat, directory) = fake(INFO);
    granted(async {
        assert_eq!(boat.delete("bx_gone").await, Ok(()));
        assert_eq!(boat.delete("bx_mine").await, Ok(()));
        assert_eq!(
            calls(&directory),
            [
                "info bx_gone --json",
                "info bx_mine --json",
                "delete bx_mine --yes --json"
            ]
        );
        let reach = boat.reach("bx_mine", true).await.unwrap();
        assert_eq!(reach.args, ["ssh", "--no-update", "--tty", "bx_mine"]);
    })
    .await;
}

#[switchy_async::test]
async fn a_missing_or_signed_out_command_explains_itself() {
    let missing = Boat {
        program: "/nonexistent/boat".into(),
    };
    let problem = granted(missing.problem()).await.unwrap();
    assert!(problem.contains("boat login"), "{problem}");
    assert!(!granted(missing.is_installed()).await);
    let (signed_out, _directory) =
        fake(r#"echo '{"error":"not signed in. run `boat login`","event":"error"}'; exit 1"#);
    assert_eq!(
        granted(signed_out.problem()).await.as_deref(),
        Some("not signed in. run `boat login`")
    );
    assert!(granted(signed_out.is_installed()).await);
    let (ready, _directory) = fake(r#"echo '{"sandboxes":[]}'"#);
    assert_eq!(granted(ready.problem()).await, None);
}

#[test]
fn times_convert_to_unix_seconds() {
    assert_eq!(unix_seconds("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(unix_seconds("2000-02-29T12:00:00.5Z"), Some(951_825_600));
    assert_eq!(unix_seconds("yesterday"), None);
}
