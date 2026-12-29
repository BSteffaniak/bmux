//! `bmux machine` from creating a machine to deleting it, with a fake `boat`: its
//! sandboxes are files, and every one of them reaches the same isolated host.
use std::path::{Path, PathBuf};

use crate::harness::{Client, Host, RemoteSettings, STEP, marker, reserve_udp_port};
use crate::support::{bmux_binary, combined_output};

struct Cloud {
    root: PathBuf,
}

fn quoted(text: &std::ffi::OsStr) -> String {
    format!("'{}'", text.to_string_lossy().replace('\'', r"'\''"))
}

/// Written by another process: a child that some other test starts meanwhile would
/// inherit the open file, and Linux runs no program open for writing.
fn script(path: &Path, body: &str) {
    let written = std::process::Command::new("sh")
        .args(["-c", r#"printf %s "$1" >"$0" && chmod 700 "$0""#])
        .arg(path)
        .arg(format!("#!/bin/sh\n{body}\n"))
        .status()
        .expect("run sh");
    assert!(written.success(), "write {}", path.display());
}

impl Cloud {
    /// Put `boat` on `client`'s path. Its machines are `host`, where `bmux` is
    /// installed.
    fn new(client: &Client, host: &Host) -> Self {
        let root = client.root().join("boat");
        std::fs::create_dir_all(root.join("sandboxes")).expect("create the sandboxes");
        let installed = host.env.root().join("bin");
        std::fs::create_dir_all(&installed).expect("create the host's programs");
        std::os::unix::fs::symlink(bmux_binary(), installed.join("bmux")).expect("install bmux");

        // A login finds what its user installed.
        std::fs::write(
            host.env.root().join("home/.profile"),
            format!("PATH={}:\"$PATH\"\n", quoted(installed.as_os_str())),
        )
        .expect("write the host's profile");

        let mut login = String::from("env -u XDG_STATE_HOME SHELL=/bin/sh");
        for (key, value) in host.command(&[]).get_envs() {
            match value {
                Some(value) if key != "BMUX_TARGET" => {
                    login.push_str(&format!(" {}={}", key.to_string_lossy(), quoted(value)));
                }
                _ => {}
            }
        }
        script(
            &client.programs().join("boat"),
            &format!(
                r#"cd {root}
echo "$*" >>log
box() {{ [ -e "sandboxes/$1" ] || {{ echo '{{"code":"not_found","error":"gone"}}'; exit 1; }}; cat "sandboxes/$1"; }}
case "$1" in
list) echo "{{\"sandboxes\":[$(cat sandboxes/* 2>/dev/null | paste -sd, -)]}}";;
info) echo "{{\"sandbox\":$(box "$2" || echo null)}}"; [ -e "sandboxes/$2" ];;
new)
  id="bx_$(grep -c '^new' log)"
  echo "{{\"id\":\"$id\",\"name\":\"$5\",\"state\":\"idle\",\"labels\":{{\"machine\":\"managed\"}}}}" >"sandboxes/$id"
  echo "{{\"event\":\"created\",\"id\":\"$id\"}}";;
delete) rm "sandboxes/$2"; echo '{{}}';;
ssh)
  for command; do :; done
  exec {login} sh -c "$command";;
esac"#,
                root = quoted(root.as_os_str()),
            ),
        );
        #[cfg(feature = "bundled-plugin-ssh")]
        script(
            &client.programs().join("ssh"),
            &format!(
                r#"[ "$1" != -V ] || exit 0
for command; do :; done
exec {login} sh -c "$command""#
            ),
        );
        Self { root }
    }

    /// What was asked of `boat`.
    fn calls(&self) -> String {
        std::fs::read_to_string(self.root.join("log")).unwrap_or_default()
    }

    /// A machine that another tool made.
    fn add(&self, id: &str, name: &str) {
        let sandbox = format!(
            r#"{{"id":"{id}","name":"{name}","state":"idle","labels":{{"machine":"managed"}}}}"#
        ) + "\n";
        std::fs::write(self.root.join("sandboxes").join(id), sandbox).expect("add a sandbox");
    }

    /// Delete every sandbox behind bmux's back.
    fn lose_everything(&self) {
        std::fs::remove_dir_all(self.root.join("sandboxes")).expect("delete the sandboxes");
        std::fs::create_dir(self.root.join("sandboxes")).expect("create the sandboxes");
    }
}

/// Opens the machine `name` and uses it.
fn open(client: &Client, name: &str) {
    let mut viewer = client.terminal("machine-open", &["machine", "open", name]);
    viewer.wait_attached();
    let used = marker("machine");
    viewer.type_marker(&used);
    viewer.wait_text(&used, STEP);
    assert!(
        !viewer.raw_contains(b"bmux-pair:"),
        "the pairing link was shown"
    );
}

#[test]
fn a_machine_made_by_another_tool_is_opened_and_deleted() {
    let host = Host::start(
        "machine-o",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    let client = Client::new("machine-d", &RemoteSettings::default());
    let cloud = Cloud::new(&client, &host);
    let _server = LocalServer::start(&client);
    cloud.add("bx_opened", "build.v2");
    cloud.add("bx_unopened", "spare");

    // Saved hosts cannot have every name a machine can.
    open(&client, "build.v2");
    let hosts = client.ok(&["remote", "hosts"], "list saved hosts");
    assert!(hosts.contains("build_v2"), "{hosts}");

    // One that was never paired is only deleted.
    client.ok(
        &["machine", "delete", "spare"],
        "delete an unopened machine",
    );
    let machines = client.ok(&["machine", "list"], "list the machines");
    assert!(!machines.contains("spare"), "{machines}");
    let hosts = client.ok(&["remote", "hosts"], "list saved hosts");
    assert!(hosts.contains("build_v2"), "{hosts}");

    client.ok(&["machine", "delete", "build.v2"], "delete the machine");
    let hosts = client.ok(&["remote", "hosts"], "list saved hosts");
    assert!(hosts.contains("No saved hosts"), "{hosts}");
}

#[test]
fn a_machine_is_opened_reopened_replaced_and_deleted() {
    let host = Host::start(
        "machine-h",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    let client = Client::new("machine-c", &RemoteSettings::default());
    let cloud = Cloud::new(&client, &host);
    let _server = LocalServer::start(&client);
    let original = host.endpoint_id();

    client.ok(&["machine", "create", "work"], "create a machine");
    open(&client, "work");
    // The first open gives the machine an identity of its own.
    let first = host.endpoint_id();
    assert_ne!(first, original);

    // Later opens connect directly.
    let before = cloud.calls().matches("ssh").count();
    open(&client, "work");
    assert_eq!(cloud.calls().matches("ssh").count(), before);
    assert_eq!(host.endpoint_id(), first);

    let run = client.ok(&["machine", "run", "work", "echo a  b"], "run a line");
    assert!(run.contains("a b"), "{run}");
    let run = client.ok(&["machine", "run", "work", "echo", "a  b"], "run words");
    assert!(run.contains("a  b"), "{run}");
    let failed = client.run(&["machine", "run", "work", "exit 7"]);
    assert_eq!(
        failed.status.code(),
        Some(7),
        "{}",
        combined_output(&failed)
    );

    // Another machine under the same name, with a copy of the disk, is not
    // taken for the first.
    cloud.lose_everything();
    client.ok(&["machine", "create", "work"], "create it again");
    open(&client, "work");
    assert_ne!(host.endpoint_id(), first);
    let hosts = client.ok(&["remote", "hosts"], "list saved hosts");
    assert_eq!(hosts.matches("work").count(), 1, "{hosts}");

    // A name that is another saved host's is refused.
    client.ok(&["remote", "rename", "work", "desk"], "rename the host");
    let refused = client.run(&["machine", "create", "desk"]);
    assert!(!refused.status.success());
    let refused = combined_output(&refused);
    assert!(refused.contains("bmux remote rename desk"), "{refused}");

    // Deleting forgets the saved host, whatever it is called by now.
    client.ok(&["machine", "delete", "work"], "delete the machine");
    let hosts = client.ok(&["remote", "hosts"], "list saved hosts");
    assert!(hosts.contains("No saved hosts"), "{hosts}");
    let gone = combined_output(&client.run(&["machine", "open", "work"]));
    assert!(gone.contains("no machine is called work"), "{gone}");
    assert!(
        !cloud.calls().contains("bmux-pair:"),
        "the pairing link was an argument"
    );
}

#[cfg(feature = "bundled-plugin-ssh")]
#[test]
fn an_added_computer_keeps_its_identity_and_is_only_forgotten() {
    let host = Host::start(
        "machine-s",
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    let client = Client::new("machine-l", &RemoteSettings::default());
    let _cloud = Cloud::new(&client, &host);
    let _server = LocalServer::start(&client);
    let identity = host.endpoint_id();

    let added = client.ok(&["machine", "add", "me@desk.local"], "add a computer");
    assert!(added.contains("desk.local is running"), "{added}");
    let again = combined_output(&client.run(&["machine", "add", "desk.local"]));
    assert!(again.contains("already a machine"), "{again}");
    let made = combined_output(&client.run(&["machine", "create", "x", "--provider", "ssh"]));
    assert!(made.contains("bmux machine add"), "{made}");

    open(&client, "desk.local");
    assert_eq!(host.endpoint_id(), identity, "its pairings were reset");
    let failed = client.run(&["machine", "run", "desk.local", "exit 7"]);
    assert_eq!(
        failed.status.code(),
        Some(7),
        "{}",
        combined_output(&failed)
    );

    // Commands run there as on a paired host, by the name the user knows, and
    // whatever a login shell says is not theirs.
    std::fs::OpenOptions::new()
        .append(true)
        .open(host.env.root().join("home/.profile"))
        .and_then(|mut profile| std::io::Write::write_all(&mut profile, b"echo Welcome\n"))
        .expect("greet every login");
    let run = client.run(&["remote", "exec", "desk.local", "printf", "%s", "a  $b"]);
    assert_eq!(run.stdout, b"a  $b", "{}", combined_output(&run));
    let run = client.run(&["remote", "exec", "ssh:desk.local", "sh", "-c", "exit 9"]);
    assert_eq!(run.status.code(), Some(9), "{}", combined_output(&run));
    // bmux knows no key of it, so it can't be the one that was asked for.
    let key = host.endpoint_id().to_string();
    let run = client.run(&[
        "remote",
        "exec",
        "--key",
        &key,
        "ssh:desk.local",
        "touch",
        "made",
    ]);
    assert_eq!(run.status.code(), Some(255), "{}", combined_output(&run));
    assert!(combined_output(&run).contains("knows no key of it"));
    assert!(!host.env.root().join("home/made").exists());
    // A bmux there that is killed leaves nothing running.
    let run = client.run(&[
        "remote",
        "exec",
        "desk.local",
        "sh",
        "-c",
        "sleep 1000 & echo $$ $!; sleep 1; kill -9 $PPID; wait",
    ]);
    assert_eq!(run.status.code(), Some(255), "{}", combined_output(&run));
    let left: Vec<u32> = String::from_utf8_lossy(&run.stdout)
        .split_whitespace()
        .map(|pid| pid.parse().expect("a process id"))
        .collect();
    assert_eq!(left.len(), 2, "{}", combined_output(&run));
    crate::commands::wait_gone(&left);
    // On a terminal there too: `ssh` gives none, bmux does.
    let mut term = client.terminal(
        "machine-exec",
        &[
            "remote",
            "exec",
            "--terminal",
            "desk.local",
            "sh",
            "-c",
            "stty size; read x; exit $x",
        ],
    );
    term.expect("30 100\r", STEP);
    term.write(b"6\r");
    let exit = term.wait_exit(STEP).expect("it ends");
    assert_eq!(exit.code(), Some(6), "{}", term.text());
    // One that can keep no record says so.
    let records = host
        .env
        .state_dir
        .join("connections/commands/commands.json");
    let kept = std::fs::read(&records).expect("the record of commands");
    std::fs::write(&records, "not json").expect("damage the record");
    let run = client.run(&["remote", "exec", "desk.local", "true"]);
    assert_eq!(run.status.code(), Some(255));
    assert!(
        combined_output(&run).contains("can't keep its record"),
        "{}",
        combined_output(&run)
    );
    let run = client.run(&["remote", "result", "desk.local", "one"]);
    assert_eq!(run.status.code(), Some(255));
    let said = combined_output(&run);
    assert!(said.contains("can't keep its record"), "{said}");
    assert!(!said.contains("lost the connection"), "{said}");
    std::fs::write(&records, kept).expect("mend the record");
    // Commands run there also when the PATH leads to no shell, as a service's may.
    let profile = host.env.root().join("home/.profile");
    let usual = std::fs::read(&profile).expect("the host's profile");
    let bare = quoted(host.env.root().join("bin").as_os_str());
    std::fs::write(&profile, format!("PATH={bare}\n")).expect("leave only bmux on the PATH");
    let run = client.run(&["remote", "exec", "desk.local", "/bin/sh", "-c", "echo here"]);
    assert_eq!(run.stdout, b"here\n", "{}", combined_output(&run));
    std::fs::write(&profile, usual).expect("restore the profile");

    let hosts = client.run(&["remote", "hosts", "--check", "--json"]);
    let hosts: serde_json::Value = serde_json::from_slice(&hosts.stdout).expect("JSON");
    let desk = hosts["hosts"]
        .as_array()
        .and_then(|hosts| hosts.iter().find(|host| host["name"] == "desk.local"))
        .unwrap_or_else(|| panic!("{hosts}"));
    assert_eq!(
        (
            &desk["source"],
            &desk["how"],
            &desk["online"],
            &desk["may_run"]
        ),
        (&"ssh".into(), &"SSH".into(), &true.into(), &true.into())
    );

    let stopped = combined_output(&client.run(&["machine", "stop", "desk.local"]));
    assert!(stopped.contains("your own computer"), "{stopped}");

    client.ok(&["machine", "delete", "desk.local"], "forget the computer");
    let hosts = client.ok(&["remote", "hosts"], "list saved hosts");
    assert!(hosts.contains("No saved hosts"), "{hosts}");
    assert_eq!(host.endpoint_id(), identity);
    let machines = client.ok(&["machine", "list"], "list the machines");
    assert!(!machines.contains("desk"), "{machines}");
}

/// The server the machine providers run in, on the client's own computer.
struct LocalServer<'a>(&'a Client);

impl<'a> LocalServer<'a> {
    fn start(client: &'a Client) -> Self {
        client.ok(&["server", "start", "--daemon"], "start the local server");
        Self(client)
    }
}

impl Drop for LocalServer<'_> {
    fn drop(&mut self) {
        let _ = self.0.run(&["server", "stop"]);
    }
}
