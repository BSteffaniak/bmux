//! Pairing between two fakes: the machine is this computer's shell with a fake
//! `bmux` on its `PATH`, reached through a script; the device is another script.
use super::*;
use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_sdk::rt::io::{HostIo, HostIoSet};
use std::path::Path;
use switchy_fs::standard::temp_dir::{TempDir, tempdir};

const LINK: &str = "bmux-pair:secret";

/// The commands the machine's scripts use. Its `PATH` has these and no others: not
/// this computer's own `bmux`, and wherever this system keeps them.
const COMMANDS: [&str; 4] = ["cat", "mkdir", "sh", "sleep"];

fn find(command: &str) -> std::path::PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("a PATH"))
        .map(|directory| directory.join(command))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("no {command} on PATH"))
}

struct World {
    root: TempDir,
}

/// A program of its own. macOS inspects each new one before it first runs, which
/// can take long, so the other scripts are run by `sh`. It is written by another
/// process: a child that some other test starts meanwhile would inherit the open
/// file, and Linux runs no program open for writing.
fn program(path: &Path, body: &str) {
    let written = std::process::Command::new("sh")
        .args(["-c", r#"printf %s "$1" >"$0" && chmod 755 "$0""#])
        .arg(path)
        .arg(format!("#!/bin/sh\n{body}\n"))
        .status();
    assert!(written.unwrap().success());
}

impl World {
    /// A machine whose bmux shows `host_phrase`, and a device that shows
    /// `device_phrase`.
    fn new(host_phrase: &str, device_phrase: &str) -> Self {
        let world = Self::without_bmux();
        program(
            &world.path("bin/bmux"),
            &format!(
                r#"
echo "$*" >>"$LOG"
case "$*" in
"server status") [ -e "$HOME/running" ];;
"server start --daemon") echo starting; : >"$HOME/running";;
"remote pair --json")
  echo '{{"event":"link","link":"{LINK}"}}'
  while [ ! -e "$HOME/redeemed" ]; do sleep 0.05; done
  echo '{{"event":"request","device_name":"laptop","phrase":"{host_phrase}"}}'
  read answer; echo "answer $answer" >>"$LOG"
  [ "$answer" = yes ] || exit 1
  : >"$HOME/approved"
  echo '{{"event":"paired","device_name":"laptop"}}';;
esac"#
            ),
        );
        std::fs::write(
            world.path("device"),
            format!(
                r#"
read link; [ "$link" = "{LINK}" ] || exit 1
echo '{{"event":"phrase","phrase":"{device_phrase}"}}'
mkfifo '{root}/approved'
: >'{root}/redeemed'
read approval <'{root}/approved'
echo '{{"event":"paired","alias":"work","host_key":"key"}}'"#,
                root = world.root.path().display()
            ),
        )
        .unwrap();
        world
    }

    fn without_bmux() -> Self {
        let world = Self {
            root: tempdir().unwrap(),
        };
        std::fs::create_dir(world.path("bin")).unwrap();
        std::fs::create_dir(world.path("system")).unwrap();
        for command in COMMANDS {
            std::os::unix::fs::symlink(find(command), world.path("system").join(command)).unwrap();
        }
        let root = world.root.path().display();
        // A login that greets, and finds what its user installed.
        std::fs::write(
            world.path(".profile"),
            format!("echo Welcome!\nPATH='{root}/bin:{root}/system'\n"),
        )
        .unwrap();
        std::fs::write(
            world.path("reach"),
            format!(
                r#"exec env -i HOME='{root}' LOG='{root}/log' SHELL=/bin/sh PATH='{root}/system' sh -c "$1""#
            ),
        )
        .unwrap();
        world
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.root.path().join(name)
    }

    fn reach(&self) -> Reach {
        Reach {
            program: "sh".to_owned(),
            args: vec![self.path("reach").display().to_string()],
        }
    }

    async fn pair(&self, machine: impl Into<Option<&str>> + Send) -> Result<String, SetupError> {
        let machine = machine.into();
        let mut device = Command::new("sh");
        device.arg(self.path("device"));
        granted(pair(&self.reach(), machine, device)).await
    }

    /// What was asked of the machine's bmux since the last look.
    fn calls(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.path("log")).unwrap_or_default();
        let _ = std::fs::remove_file(self.path("log"));
        log.lines().map(ToOwned::to_owned).collect()
    }
}

async fn granted<T>(work: impl Future<Output = T>) -> T {
    BackgroundTasks::new()
        .with_host_io(HostIoSet::NONE.with(HostIo::Process))
        .scoped(work)
        .await
}

#[switchy_async::test]
async fn equal_phrases_pair_a_prepared_machine() {
    let world = World::new("a-b", "a-b");
    assert_eq!(world.pair("cloud/1").await.unwrap(), "key");
    assert_eq!(
        world.calls(),
        [
            "server status",
            "server start --daemon",
            "remote reset --yes",
            "remote enable --yes",
            "remote pair --json",
            "answer yes",
        ]
    );
}

#[switchy_async::test]
async fn a_computer_the_user_already_had_keeps_its_identity() {
    let world = World::new("a-b", "a-b");
    assert_eq!(world.pair(None).await.unwrap(), "key");
    let calls = world.calls();
    assert!(
        !calls.iter().any(|call| call.contains("reset")),
        "{calls:?}"
    );
    assert!(calls.contains(&"remote pair --json".to_owned()));
}

#[switchy_async::test]
async fn a_script_reaches_the_machine_unchanged() {
    let world = World::without_bmux();
    for text in ["it's", r"a\\b\'c", "a\nb", "$HOME `id` \"q\""] {
        let line = login(&format!("printf %s {}; cat; exit 3", quote(text)));
        let output = granted(async {
            on_machine(&world.reach(), &line)
                .stdin(Stdio::null())
                .output()
                .await
                .unwrap()
        })
        .await;
        assert_eq!(output.status.code(), Some(3));
        let shown = String::from_utf8(output.stdout).unwrap();
        assert_eq!(shown, format!("Welcome!\n{text}"));
    }
}

#[switchy_async::test]
async fn different_phrases_are_refused() {
    let world = World::new("a-b", "a-c");
    let error = world.pair("cloud/1").await.unwrap_err();
    assert!(matches!(error, SetupError::PhraseMismatch), "{error}");
    assert_eq!(world.calls().last().unwrap(), "answer no");
}

#[switchy_async::test]
async fn a_machine_without_bmux_says_so() {
    let world = World::without_bmux();
    let error = world.pair("cloud/1").await.unwrap_err();
    assert!(matches!(error, SetupError::NotInstalled), "{error}");
    let error = granted(start_server(&world.reach())).await.unwrap_err();
    assert!(matches!(error, SetupError::NotInstalled), "{error}");
}

#[switchy_async::test]
async fn only_a_copied_identity_is_replaced() {
    let world = World::new("a-b", "a-b");
    granted(async {
        own_identity(&world.reach(), "cloud/1").await.unwrap();
        assert!(world.calls().contains(&"remote reset --yes".to_owned()));
        // Another computer opens the same machine.
        own_identity(&world.reach(), "cloud/1").await.unwrap();
        assert_eq!(world.calls(), ["server status"]);
        // The same disk under another machine.
        own_identity(&world.reach(), "cloud/2").await.unwrap();
        assert_eq!(world.calls(), ["server status", "remote reset --yes"]);
    })
    .await;
}

#[switchy_async::test]
async fn an_unreachable_machine_is_reported() {
    let world = World::without_bmux();
    let reach = Reach {
        program: "/nonexistent/reach".into(),
        args: Vec::new(),
    };
    let error = granted(start_server(&reach)).await.unwrap_err();
    assert!(matches!(error, SetupError::Io { .. }), "{error}");
    std::fs::write(world.path("reach"), "exit 7").unwrap();
    let error = world.pair("cloud/1").await.unwrap_err();
    assert!(matches!(error, SetupError::Machine), "{error}");
}
