use super::*;
use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_sdk::rt::io::{HostIo, HostIoSet};
use switchy_fs::standard::temp_dir::{TempDir, tempdir};

/// An `ssh` that logs its arguments. `off` and `locked` refuse; others run the
/// command.
const SSH: &str = r#"#!/bin/sh
echo "$*" >>"$0.log"
while [ "$1" != -- ] && [ $# -gt 1 ]; do shift; done
case "$2" in
off) echo "warning" >&2; echo "ssh: connect to host off port 22: Operation timed out" >&2; exit 255;;
locked) echo "me@locked: Permission denied (publickey,password)." >&2; exit 255;;
esac
[ $# -lt 3 ] || exec sh -c "$3"
"#;

/// Run `work` with the host IO this plugin declares.
async fn granted<T>(work: impl Future<Output = T>) -> T {
    BackgroundTasks::new()
        .with_host_io(HostIoSet::NONE.with(HostIo::Process))
        .scoped(work)
        .await
}

fn fake() -> (Ssh, TempDir) {
    let directory = tempdir().unwrap();
    let program = directory.path().join("ssh");
    // Written by another process: a child that some other test starts meanwhile
    // would inherit the open file, and Linux runs no program open for writing.
    let written = std::process::Command::new("sh")
        .args(["-c", r#"printf %s "$1" >"$0" && chmod 755 "$0""#])
        .arg(&program)
        .arg(SSH)
        .status();
    assert!(written.unwrap().success());
    let ssh = Ssh {
        program,
        saved: Some(directory.path().join("data/computers.json")),
        saving: Mutex::default(),
    };
    (ssh, directory)
}

fn log(directory: &TempDir) -> String {
    std::fs::read_to_string(directory.path().join("ssh.log")).unwrap_or_default()
}

fn reason(error: MachineError) -> String {
    match error {
        MachineError::Failed { reason } | MachineError::Unsupported { reason } => reason,
        MachineError::NotFound => "not found".to_owned(),
    }
}

#[switchy_async::test]
async fn computers_are_saved_and_removed() {
    let (ssh, directory) = fake();
    granted(async {
        assert_eq!(ssh.list().await, Ok(Vec::new()));
        let machine = ssh.add("big".into(), "me@box").await.unwrap();
        assert_eq!(
            (&*machine.id, machine.state),
            ("ssh-big", MachineState::Running)
        );
        let again = ssh.add("big".into(), "other").await.unwrap_err();
        assert_eq!(reason(again), "that name is taken");
        assert_eq!(ssh.list().await, Ok(vec![machine]));
        // bcode reads and writes the same file.
        let saved = std::fs::read(directory.path().join("data/computers.json")).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(
            saved,
            serde_json::json!([{"name": "big", "address": "me@box"}])
        );
        ssh.remove("ssh-big").unwrap();
        ssh.remove("ssh-big").unwrap();
        assert_eq!(ssh.get("ssh-big").await, Err(MachineError::NotFound));
        assert_eq!(ssh.reach("ssh-big", true), Err(MachineError::NotFound));
    })
    .await;
}

#[switchy_async::test]
async fn only_a_computer_that_answers_is_added() {
    let (ssh, directory) = fake();
    granted(async {
        let off = ssh.add("a".into(), "off").await.unwrap_err();
        assert_eq!(
            reason(off),
            "ssh: connect to host off port 22: Operation timed out"
        );
        let locked = ssh.add("b".into(), "locked").await.unwrap();
        assert_eq!(locked.state, MachineState::Running);
        assert!(locked.detail.unwrap().contains("password"));
        let before = log(&directory);
        for address in ["-oProxyCommand=x", "a b", "", "a;b", "$(x)"] {
            assert!(ssh.add("d".into(), address).await.is_err(), "{address}");
        }
        assert_eq!(
            before,
            log(&directory),
            "a refused address was connected to"
        );
    })
    .await;
}

#[switchy_async::test]
async fn commands_arrive_unchanged_with_their_input_and_result() {
    let (ssh, directory) = fake();
    granted(ssh.add("big".into(), "me@box")).await.unwrap();
    let reached = ssh.reach("ssh-big", false).unwrap();
    let run = |command: &str| {
        let output = std::process::Command::new("sh")
            .args(["-c", r#"printf in | "$0" "$@""#])
            .arg(&reached.program)
            .args(&reached.args)
            .arg(command)
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    let large = "x".repeat(5000);
    for text in ["it's", r"a\\b\'c", "a\nb", "$HOME `id` \"q\" !1 %d", &large] {
        let quoted = text.replace('\'', r"'\''");
        assert_eq!(
            run(&format!("printf %s '{quoted}'")),
            (Some(0), text.to_owned())
        );
    }
    assert_eq!(run("cat; exit 3"), (Some(3), "in".to_owned()));

    let opened = ssh.reach("ssh-big", true).unwrap();
    let status = std::process::Command::new(&opened.program)
        .args(&opened.args)
        .status();
    assert!(status.unwrap().success());
    assert_eq!(log(&directory).lines().last(), Some("-t -- me@box"));
}

#[switchy_async::test]
async fn a_missing_command_explains_itself() {
    let (mut ssh, _directory) = fake();
    assert_eq!(granted(ssh.problem()).await, None);
    ssh.program = "/nonexistent/ssh".into();
    assert!(granted(ssh.problem()).await.unwrap().contains("ssh"));
}
