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

/// A `gh` that logs its arguments and input. Run 1 is waiting, 2 is ready, 3 has failed, 4 is
/// another workflow's, 5 is being prepared.
const GH: &str = r#"#!/bin/sh
input=$(cat)
echo "$* $input" >>"$0.log"
run() {
    printf '{"id":%s,"status":"%s","conclusion":%s,"display_title":"%s","path":"%s","html_url":"https://run/%s"}' \
        "$1" "$2" "$3" "$4" "$5" "$1"
}
ours=.github/workflows/machine.yml
one() { run 1 queued null "machine a (60 min)" "$ours@main"; }
two() { run 2 in_progress null "machine b (60 min)" "$ours"; }
three() { run 3 completed '"failure"' "machine c (60 min)" "$ours"; }
four() { run 4 in_progress null "machine d (60 min)" ".github/workflows/ci.yml"; }
five() { run 5 in_progress null "machine e (60 min)" "$ours"; }
missing() { echo "gh: Not Found (HTTP 404)" >&2; exit 1; }
case "$1 $2" in
"run download")
    while [ "$1" != --dir ]; do shift; done
    printf 'endpointabc123\n' >"$2/ticket"
    printf 'ssh-ed25519 AAAAkey+/=\n' >"$2/host_key"
    echo runner >"$2/user"
    echo 1798071266 >"$2/ends" ;;
"api repos/me/work/actions/workflows/machine.yml/runs"*)
    printf '{"workflow_runs":[%s,%s,%s,%s]}' "$(one)" "$(two)" "$(three)" "$(five)" ;;
"api repos/me/work/actions/workflows/machine.yml/dispatches") echo '{"workflow_run_id":1}' ;;
"api repos/me/work/actions/runs/1") one ;;
"api repos/me/work/actions/runs/2") two ;;
"api repos/me/work/actions/runs/3") three ;;
"api repos/me/work/actions/runs/4") four ;;
"api repos/me/work/actions/runs/2/artifacts") echo '{"artifacts":[{"name":"machine"}]}' ;;
"api repos/me/work/actions/runs/5/artifacts") echo '{"artifacts":[]}' ;;
"api repos/me/work/actions/runs/"*/cancel) echo '{}' ;;
"api repos/me/work/contents/"*) echo '{}' ;;
"api repos/me/new/contents/"*) [ "$4" = PUT ] || missing; echo '{}' ;;
"api repos/me/work") echo '{"default_branch":"trunk"}' ;;
*) missing ;;
esac
"#;

fn fake() -> (Github, TempDir) {
    let directory = tempdir().expect("directory");
    let gh = directory.path().join("gh");
    // Another process writes it. A program this one is still writing cannot run, and programs
    // started by other tests meanwhile would keep it open.
    let written = std::process::Command::new("sh")
        .args(["-c", r#"printf %s "$1" >"$0" && chmod 755 "$0""#])
        .arg(&gh)
        .arg(GH)
        .status();
    assert!(written.expect("shell").success());
    let home = directory.path().join("home");
    std::fs::create_dir(&home).expect("home");
    std::fs::write(home.join("repository"), "me/work\n").expect("repository");
    // Nothing is downloaded in tests.
    std::fs::write(home.join("dumbpipe-0.40.4"), "").expect("pipe");
    let github = Github {
        gh,
        home: Some(home),
    };
    (github, directory)
}

fn calls(directory: &TempDir) -> Vec<String> {
    std::fs::read_to_string(directory.path().join("gh.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn request(hours: u64) -> CreateRequest {
    CreateRequest {
        name: "work".into(),
        copy_of: None,
        size: None,
        lifetime_seconds: hours * 3600,
    }
}

#[switchy_async::test]
async fn a_new_machine_is_told_which_key_may_connect() {
    let (github, directory) = fake();
    let mut wanted = request(2);
    wanted.size = Some("macos-15".into());
    let machine = granted(github.create(&wanted)).await.expect("created");
    assert_eq!(
        (&*machine.id, machine.state),
        ("gh-1", MachineState::Starting)
    );
    let calls = calls(&directory);
    let (_, body) = calls[1].split_once("--input - ").expect("body");
    let body: serde_json::Value = serde_json::from_str(body).expect("json");
    assert_eq!(body["ref"], "trunk");
    assert_eq!(body["inputs"]["minutes"], "120");
    assert_eq!(body["inputs"]["runner"], "macos-15");
    let key = body["inputs"]["key"].as_str().expect("key");
    assert!(key.starts_with("ssh-ed25519 "));
    let again = granted(github.key()).await.expect("key");
    assert_eq!(key, again, "every machine is opened by the same key");
}

#[switchy_async::test]
async fn what_a_runner_cannot_do_is_refused_before_anything_starts() {
    let (github, directory) = fake();
    let long = granted(github.create(&request(7))).await.expect_err("long");
    assert!(matches!(long, MachineError::Unsupported { .. }));
    let mut copy = request(1);
    copy.copy_of = Some("gh-2".into());
    let copied = granted(github.create(&copy)).await.expect_err("copy");
    assert!(matches!(copied, MachineError::Unsupported { .. }));
    assert_eq!(calls(&directory), Vec::<String>::new());
}

#[switchy_async::test]
async fn only_machines_that_have_not_ended_are_listed() {
    let (github, directory) = fake();
    let machines = granted(github.list()).await.expect("machines");
    let shown: Vec<_> = machines
        .iter()
        .map(|machine| (&*machine.name, machine.state, machine.stops_at))
        .collect();
    assert_eq!(
        shown,
        [
            ("a", MachineState::Starting, None),
            ("b", MachineState::Running, Some(1_798_071_266)),
            ("e", MachineState::Starting, None),
        ]
    );
    assert!(
        machines[0]
            .detail
            .as_deref()
            .expect("detail")
            .contains("free runner")
    );
    granted(github.delete("gh-2")).await.expect("deleted");
    assert_eq!(granted(github.list()).await.expect("machines").len(), 2);
    let asked = calls(&directory);
    let downloads = asked.iter().filter(|call| call.starts_with("run download"));
    assert_eq!(downloads.count(), 1, "a runner's address is asked for once");
}

#[switchy_async::test]
async fn an_ended_run_explains_itself_and_other_runs_are_never_touched() {
    let (github, directory) = fake();
    let ended = granted(github.get("gh-3")).await.expect("ended");
    assert_eq!(ended.state, MachineState::Failed);
    assert!(
        ended
            .detail
            .expect("detail")
            .contains("failure, see https://run/3")
    );
    for id in ["gh-4", "gh-9", "4", "gh-x", "bx_a"] {
        assert_eq!(granted(github.get(id)).await, Err(MachineError::NotFound));
        granted(github.delete(id)).await.expect("nothing to delete");
    }
    granted(github.delete("gh-3")).await.expect("already ended");
    assert!(!calls(&directory).iter().any(|call| call.contains("cancel")));
}

#[switchy_async::test]
async fn a_machine_is_reached_with_its_own_key_and_the_host_key_it_named() {
    let (github, directory) = fake();
    let command = granted(github.reach("gh-2", true)).await.expect("command");
    assert_eq!(command.program, "ssh");
    assert_eq!(command.args[..3], ["-F", "none", "-t"]);
    assert_eq!(
        command.args.last().map(String::as_str),
        Some("runner@machine")
    );
    let proxy = command
        .args
        .iter()
        .find(|arg| arg.starts_with("ProxyCommand="));
    assert!(
        proxy
            .expect("proxy")
            .ends_with("dumbpipe-0.40.4\" connect endpointabc123 2>/dev/null")
    );
    assert!(
        command
            .args
            .contains(&"StrictHostKeyChecking=yes".to_owned())
    );
    let known = directory.path().join("home/runs/2/known_hosts");
    let known = std::fs::read_to_string(known).expect("known");
    assert_eq!(known, "machine ssh-ed25519 AAAAkey+/=\n");
    assert!(granted(github.reach("gh-5", false)).await.is_err());

    let share = directory.path().join("home/runs/2/share");
    for (file, text) in [
        ("ticket", "a; reboot"),
        ("user", "-oProxyCommand=x"),
        ("host_key", "x"),
    ] {
        let before = std::fs::read_to_string(share.join(file)).expect("file");
        std::fs::write(share.join(file), text).expect("changed");
        assert!(
            granted(github.reach("gh-2", false)).await.is_err(),
            "{file}"
        );
        std::fs::write(share.join(file), before).expect("restored");
    }
}

#[switchy_async::test]
async fn a_repository_gets_the_workflow_only_when_it_has_none() {
    let (github, directory) = fake();
    assert!(!granted(github.init("me/work")).await.expect("has one"));
    assert!(granted(github.init("me/new")).await.expect("added"));
    assert_eq!(github.repository().expect("chosen"), "me/new");
    let puts = calls(&directory);
    let puts: Vec<_> = puts.iter().filter(|call| call.contains("PUT")).collect();
    assert_eq!(puts.len(), 1);
    assert!(puts[0].contains(&granted(encoded(WORKFLOW)).await.expect("encoded")));
    for repository in ["me", "me/", "../x", "me/a b", "me/a/b", "-x/y"] {
        assert!(
            granted(github.init(repository)).await.is_err(),
            "{repository}"
        );
    }
    // The chosen repository lost its workflow.
    let problem = granted(github.problem()).await.expect("problem");
    assert!(problem.contains("bmux github-machines init me/new"));
}

#[switchy_async::test]
async fn a_missing_command_or_repository_explains_itself() {
    let (mut github, directory) = fake();
    assert_eq!(granted(github.problem()).await, None);
    github.gh = "/nonexistent/gh".into();
    assert!(
        granted(github.problem())
            .await
            .expect("problem")
            .contains("gh auth login")
    );
    assert!(github.is_set_up());
    std::fs::remove_file(directory.path().join("home/repository")).expect("removed");
    assert!(!github.is_set_up());
    assert!(
        granted(github.problem())
            .await
            .expect("problem")
            .contains("github-machines init")
    );
}
