//! `bmux remote exec`: commands on a host with their streams, codes and ends.
use std::io::{Read as _, Write as _};
use std::net::{Ipv6Addr, SocketAddr};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::harness::{Client, Host, RemoteSettings, Role, STEP, pair_only, reserve_udp_port};
use crate::support::combined_output;
use crate::udp_proxy::UdpProxy;
use crate::{ALIAS, DEVICE, signal};

/// Runs `command` with `input`, and takes all it writes.
fn feed(mut command: Command, input: Vec<u8>) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn a command");
    let mut stdin = child.stdin.take().expect("piped");
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output().expect("take its output");
    writer.join().expect("write its input");
    output
}

/// Bytes of every value, no two parts alike.
fn noise(length: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()[3]
    })
    .take(length)
    .collect()
}

fn exec<'a>(args: &[&'a str]) -> Vec<&'a str> {
    [&["remote", "exec"], args].concat()
}

fn result(client: &Client, id: &str) -> Value {
    let output = client.run(&["remote", "result", ALIAS, id, "--json"]);
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", combined_output(&output)))
}

/// Waits until the host says the command `id` ended.
pub fn ended(client: &Client, id: &str) -> Value {
    let deadline = Instant::now() + STEP;
    loop {
        let result = result(client, id);
        if result["state"] != "running" {
            return result;
        }
        assert!(Instant::now() < deadline, "{id} still runs: {result}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Starts a command that ignores hangups with a child of its own, and waits
/// until both run: their process ids.
fn family(client: &Client, id: &str) -> (Child, Vec<u32>) {
    family_of(client, id, |command| command)
}

/// [`family`], run by what `wrap` makes of the command.
fn family_of(
    client: &Client,
    id: &str,
    wrap: impl FnOnce(Command) -> Command,
) -> (Child, Vec<u32>) {
    let command = client.command(&exec(&[
        "--id",
        id,
        "--result",
        "result.json",
        ALIAS,
        "sh",
        "-c",
        "sleep 1000 & echo $$ $!; wait",
    ]));
    let mut child = wrap(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn a command");
    let mut line = Vec::new();
    let output = child.stdout.as_mut().expect("piped");
    while !line.ends_with(b"\n") {
        let mut byte = [0];
        output.read_exact(&mut byte).expect("the command started");
        line.push(byte[0]);
    }
    let pids = String::from_utf8(line)
        .expect("numbers")
        .split_whitespace()
        .map(|pid| pid.parse().expect("a number"))
        .collect();
    (child, pids)
}

/// A command that leaves a `sleep` in a session of its own and says its process id. It fails if
/// that did not start, so that a missing program does not look like work that bmux ended. macOS
/// has no `setsid`.
const DETACH: &str = r#"
started=$(mktemp) || exit
detach() {
    if command -v setsid >/dev/null; then exec setsid "$@"; fi
    exec perl -MPOSIX -e 'setsid() or die "setsid: $!"; exec @ARGV or die "exec: $!"' "$@"
}
detach sh -c 'echo $$ >"$0"; exec sleep 1000' "$started" </dev/null >/dev/null 2>"$started.err" &
tries=0
until [ -s "$started" ] || [ $tries = 100 ]; do
    sleep 0.1
    tries=$((tries + 1))
done
cat "$started"
if [ ! -s "$started" ]; then
    echo "the work to detach did not start: $(cat "$started.err")" >&2
    code=1
fi
rm -f "$started" "$started.err"
exit ${code:-0}
"#;

fn runs(pid: u32) -> bool {
    // A zombie runs no more.
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("run ps");
    let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    !state.is_empty() && !state.starts_with('Z')
}

pub fn wait_gone(pids: &[u32]) {
    let deadline = Instant::now() + STEP;
    while pids.iter().any(|pid| runs(*pid)) {
        assert!(Instant::now() < deadline, "{pids:?} still run");
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn written(client: &Client) -> Value {
    let text = std::fs::read(client.root().join("result.json")).expect("a result was written");
    serde_json::from_slice(&text).expect("the result is JSON")
}

pub struct Pair {
    pub host: Host,
    pub client: Client,
}

pub fn pair(label: &str, role: Role) -> Pair {
    let host = Host::start(
        &format!("{label}-h"),
        RemoteSettings::loopback_host(reserve_udp_port()),
    );
    let client = Client::new(&format!("{label}-c"), &RemoteSettings::default());
    pair_only(&host, &client, ALIAS, DEVICE, role);
    Pair { host, client }
}

#[test]
fn gate14_a_command_has_its_own_streams_arguments_and_code() {
    let Pair { host, client } = pair("exec", Role::Full);

    // Nothing reads the arguments but the program.
    let odd = ["a  b", "$HOME", "*", "'\"", "", "--json", "ü\nx"];
    let output = client.run(&exec(
        &[&[ALIAS, "--", "printf", "[%s]"][..], &odd[..]].concat(),
    ));
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        combined_output(&output)
    );
    let expected: String = odd.iter().map(|arg| format!("[{arg}]")).collect();
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);

    // More than every buffer on the way, there and back.
    let bytes = noise(3 * 1024 * 1024);
    let output = feed(client.command(&exec(&[ALIAS, "cat"])), bytes.clone());
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        combined_output(&output)
    );
    assert!(output.stdout == bytes, "{} bytes came", output.stdout.len());

    // Errors apart, a code of its own, a directory and variables.
    let mut command = client.command(&exec(&[
        "--dir",
        "/",
        "--env",
        "ONE=1",
        "--env",
        "SECRET",
        "--id",
        "first",
        "--result",
        "result.json",
        ALIAS,
        "sh",
        "-c",
        r#"echo "$ONE $SECRET $(pwd)"; echo no >&2; exit 7"#,
    ]));
    command.env("SECRET", "swordfish");
    let output = feed(command, Vec::new());
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, b"1 swordfish /\n");
    assert_eq!(output.stderr, b"no\n");
    let said = written(&client);
    assert_eq!(
        (&said["state"], &said["code"], &said["host"], &said["id"]),
        (&"exited".into(), &7.into(), &ALIAS.into(), &"first".into())
    );
    let known = result(&client, "first");
    assert_eq!(
        (&known["state"], &known["code"]),
        (&"exited".into(), &7.into())
    );

    // An id runs once.
    let again = client.run(&exec(&["--id", "first", ALIAS, "true"]));
    assert_eq!(
        again.status.code(),
        Some(255),
        "{}",
        combined_output(&again)
    );
    let missing = client.run(&exec(&[
        "--result",
        "result.json",
        ALIAS,
        "no-such-program",
    ]));
    assert_eq!(
        missing.status.code(),
        Some(127),
        "{}",
        combined_output(&missing)
    );
    assert_eq!(written(&client)["why"], "no-program");
    assert_eq!(result(&client, "never")["state"], "none");

    // The owner sees what ran, and nothing that may be a secret.
    let log = host.ok(&["remote", "log", "--json"], "read the audit log");
    assert!(
        log.contains("\"command\"") && log.contains("printf"),
        "{log}"
    );
    assert!(
        log.contains(DEVICE) && log.contains("exited with 7"),
        "{log}"
    );
    for hidden in ["swordfish", "$HOME", "ONE", "exit 7"] {
        assert!(!log.contains(hidden), "{hidden} is in the log: {log}");
    }
    client.assert_daemonless();
}

#[test]
fn gate14_a_key_means_one_computer() {
    let Pair { host, client } = pair("key", Role::Full);
    let hosts = client.run(&["remote", "hosts", "--json"]);
    let hosts: Value = serde_json::from_slice(&hosts.stdout).expect("the hosts are JSON");
    let key = hosts["hosts"][0]["host_key"].as_str().expect("a key");
    // A key, but another computer's.
    let other = "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";
    let made = host.env.root().join("home/made");
    let check = |id: &str| {
        for (name, args) in [("key", &[key][..]), ("name", &["--key", key, ALIAS])] {
            let id = format!("{id}-{name}");
            let options = ["remote", "exec", "--id", &id];
            let run = client.run(&[&options[..], args, &["echo", "here"]].concat());
            assert_eq!(run.stdout, b"here\n", "{}", combined_output(&run));
            let told = client.run(&[&["remote", "result"], args, &[&id, "--json"]].concat());
            let told: Value = serde_json::from_slice(&told.stdout).expect("a result");
            assert_eq!(told["state"], "exited", "{told}");
        }
        for (args, why) in [
            (&["--key", other, ALIAS][..], "other-host"),
            (&["--key", other, key], "other-host"),
            (&[other], "unknown-host"),
        ] {
            let options = ["remote", "exec", "--result", "result.json"];
            let run = client.run(&[&options[..], args, &["touch", "made"]].concat());
            assert_eq!(run.status.code(), Some(255), "{}", combined_output(&run));
            let said = written(&client);
            assert_eq!(
                (&said["state"], &said["why"]),
                (&"unreachable".into(), &why.into()),
                "{said}"
            );
            let told = client.run(&[&["remote", "result"], args, &["one"]].concat());
            assert_eq!(told.status.code(), Some(255), "{}", combined_output(&told));
        }
        assert!(!made.exists());
    };
    check("direct");
    // And through the local server's tunnel.
    client.ok(&["server", "start", "--daemon"], "start the local server");
    check("server");
    client.ok(&["server", "stop"], "stop the local server");
}

/// A server that hangs takes connections, as the system does that for it, and says nothing.
#[cfg(unix)]
#[test]
fn gate14_a_server_that_hangs_is_passed_over() {
    let Pair { host, client } = pair("hung", Role::Full);
    let hosts = client.ok(&["remote", "hosts", "--json"], "list the hosts");
    let hosts: Value = serde_json::from_str(&hosts).expect("the hosts are JSON");
    let key = hosts["hosts"][0]["host_key"].as_str().expect("a key");
    let runtime = client.root().join("runtime");
    std::fs::create_dir_all(&runtime).expect("make its directory");
    let silent = std::os::unix::net::UnixListener::bind(runtime.join("server.sock"))
        .expect("listen as a server");
    let run = client.run(&exec(&["--key", key, ALIAS, "echo", "here"]));
    assert_eq!(run.stdout, b"here\n", "{}", combined_output(&run));
    silent.set_nonblocking(true).expect("do not wait");
    assert!(silent.accept().is_ok(), "the server was not asked");
    // The key still means one computer.
    let other = "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";
    let run = client.run(&exec(&["--key", other, ALIAS, "touch", "made"]));
    assert_eq!(run.status.code(), Some(255), "{}", combined_output(&run));
    assert!(!host.env.root().join("home/made").exists());
}

#[test]
fn gate14_a_command_that_ends_before_its_input_is_heard_to_the_end() {
    let Pair {
        host: _host,
        client,
    } = pair("early", Role::Full);
    let input = noise(4 * 1024 * 1024);
    let script = "head -c 100000 /dev/zero; echo disk full >&2; exit 1";
    let check = || {
        for _ in 0..8 {
            let command = client.command(&exec(&[
                "--result",
                "result.json",
                ALIAS,
                "sh",
                "-c",
                script,
            ]));
            let output = feed(command, input.clone());
            assert_eq!(
                (output.status.code(), output.stdout.len()),
                (Some(1), 100_000),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stderr, b"disk full\n");
            assert_eq!(written(&client)["state"], "exited");
        }
    };
    check();
    // And through the local server's tunnel.
    client.ok(&["server", "start", "--daemon"], "start the local server");
    check();
    client.ok(&["server", "stop"], "stop the local server");
}

#[test]
fn gate14_a_command_under_nohup_outlives_the_logout() {
    let Pair {
        host: _host,
        client,
    } = pair("nohup", Role::Full);
    let (child, pids) = family_of(&client, "kept", |command| {
        let mut nohup = Command::new("nohup");
        nohup.arg(command.get_program()).args(command.get_args());
        if let Some(directory) = command.get_current_dir() {
            nohup.current_dir(directory);
        }
        for (name, value) in command.get_envs() {
            match value {
                Some(value) => nohup.env(name, value),
                None => nohup.env_remove(name),
            };
        }
        nohup
    });
    signal(child.id(), "HUP");
    // Asked after the hangup, so it was dealt with.
    assert_eq!(result(&client, "kept")["state"], "running");
    std::thread::sleep(Duration::from_millis(500));
    assert!(pids.iter().all(|pid| runs(*pid)), "it was hung up");
    signal(child.id(), "TERM");
    let output = child.wait_with_output().expect("it ends");
    assert_eq!(output.status.code(), Some(143));
    wait_gone(&pids);
}

#[test]
fn gate14_the_hosts_say_who_may_run_commands() {
    let Pair { host, client } = pair("rights", Role::ViewOnly);
    let hosts = |args: &[&str]| -> Value {
        let output = client.run(&[&["remote", "hosts", "--json"], args].concat());
        serde_json::from_slice(&output.stdout).expect("the hosts are JSON")
    };
    // Known from pairing, without asking.
    let known = hosts(&[]);
    assert_eq!(known["hosts"][0]["name"], ALIAS, "{known}");
    assert_eq!(known["hosts"][0]["may_run"], false, "{known}");
    let refused = client.run(&exec(&["--result", "result.json", ALIAS, "touch", "made"]));
    assert_eq!(refused.status.code(), Some(255));
    assert_eq!(written(&client)["why"], "not-allowed");
    assert!(!host.env.root().join("home/made").exists());

    // As soon as the owner says so, over the same pairing; and no longer.
    host.ok(&["remote", "role", DEVICE, "full"], "allow the device");
    let asked = hosts(&["--check"]);
    let asked = &asked["hosts"][0];
    assert_eq!(
        (
            &asked["may_run"],
            &asked["online"],
            &asked["system"],
            &asked["processor"]
        ),
        (
            &true.into(),
            &true.into(),
            &std::env::consts::OS.into(),
            &std::env::consts::ARCH.into()
        ),
        "{asked}"
    );
    client.ok(&exec(&[ALIAS, "touch", "made"]), "run a command");
    host.ok(&["remote", "role", DEVICE, "view-only"], "forbid it again");
    let refused = client.run(&exec(&[ALIAS, "true"]));
    assert_eq!(
        refused.status.code(),
        Some(255),
        "{}",
        combined_output(&refused)
    );
    host.ok(&["remote", "revoke", DEVICE], "revoke the device");
    let refused = client.run(&exec(&["--result", "result.json", ALIAS, "true"]));
    assert_eq!(refused.status.code(), Some(255));
    assert_eq!(written(&client)["state"], "unreachable");
}

#[test]
fn gate14_an_owner_turns_commands_off() {
    let host = Host::start(
        "exec-off-h",
        RemoteSettings {
            commands: Some(false),
            ..RemoteSettings::loopback_host(reserve_udp_port())
        },
    );
    let client = Client::new("exec-off-c", &RemoteSettings::default());
    pair_only(&host, &client, ALIAS, DEVICE, Role::Full);
    let refused = client.run(&exec(&["--result", "result.json", ALIAS, "true"]));
    assert_eq!(refused.status.code(), Some(255));
    assert_eq!(written(&client)["why"], "turned-off");
}

#[test]
fn gate14_cancelling_ends_everything_the_command_started() {
    let Pair {
        host: _host,
        client,
    } = pair("cancel", Role::Full);
    let (child, pids) = family(&client, "cancelled");
    assert!(pids.iter().all(|pid| runs(*pid)));
    signal(child.id(), "TERM");
    let output = child.wait_with_output().expect("it ends");
    assert_eq!(
        output.status.code(),
        Some(143),
        "{}",
        combined_output(&output)
    );
    let said = written(&client);
    assert_eq!(
        (&said["state"], &said["signal"]),
        (&"signalled".into(), &15.into())
    );
    wait_gone(&pids);
    assert_eq!(result(&client, "cancelled")["stopped"], "asked");

    // One that is killed can't say so, and its command ends all the same.
    let (mut child, pids) = family(&client, "killed");
    child.kill().expect("kill bmux");
    child.wait().expect("reap bmux");
    wait_gone(&pids);
    let known = ended(&client, "killed");
    assert_eq!(known["stopped"], "connection-lost", "{known}");
    // Work that was detached goes on.
    let detached = client.ok(&exec(&[ALIAS, "sh", "-c", DETACH]), "detach some work");
    let pid: u32 = detached.trim().parse().expect("a process id");
    assert!(runs(pid), "the detached work was ended");
    signal(pid, "KILL");
}

/// How many connections and links the host has.
fn connections(host: &Host) -> usize {
    let status = host.ok(&["remote", "status", "--json"], "ask for status");
    let status: Value = serde_json::from_str(&status).expect("the status is JSON");
    ["live_connections", "live_links"]
        .map(|kind| status["host"][kind].as_array().map_or(0, Vec::len))
        .iter()
        .sum()
}

#[test]
fn gate14_commands_share_the_servers_connection() {
    let Pair { host, client } = pair("shared", Role::Full);
    client.ok(&["server", "start", "--daemon"], "start the local server");
    client.ok(&exec(&[ALIAS, "true"]), "the first command");
    let alone = connections(&host);
    let running: Vec<_> = (0..12)
        .map(|index| {
            client
                .command(&exec(&[ALIAS, "sh", "-c", "read line; echo $line $0"]))
                .arg(index.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn a command")
        })
        .collect();
    let hosts = client.ok(&["remote", "hosts", "--json"], "list the hosts");
    let hosts: Value = serde_json::from_str(&hosts).expect("the hosts are JSON");
    assert_eq!(hosts["complete"], true, "{hosts}");
    assert_eq!(hosts["hosts"][0]["online"], true, "{hosts}");
    // Those a link has no room for share one more.
    assert!(
        connections(&host) <= alone + 1,
        "the commands made connections of their own"
    );
    for (index, mut child) in running.into_iter().enumerate() {
        child
            .stdin
            .take()
            .expect("piped")
            .write_all(b"go\n")
            .expect("tell it to go");
        let output = child.wait_with_output().expect("it ends");
        assert_eq!(output.stdout, format!("go {index}\n").as_bytes());
    }
    client.ok(&["server", "stop"], "stop the local server");
}

#[test]
fn gate14_a_lost_connection_is_no_failed_command() {
    // The proxy is the only path, as in gate 4.
    let host_port = reserve_udp_port();
    let proxy = UdpProxy::start(
        SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        SocketAddr::from(([127, 0, 0, 1], host_port)),
    );
    let mut settings = RemoteSettings::loopback_host(host_port);
    settings.external_addrs = vec![proxy.addr()];
    let host = Host::start("exec-lost-h", settings);
    let client = Client::new(
        "exec-lost-c",
        &RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            ..RemoteSettings::default()
        },
    );
    pair_only(&host, &client, ALIAS, DEVICE, Role::Full);
    let (child, pids) = family(&client, "lost");
    proxy.blackhole(true);
    let output = child.wait_with_output().expect("it gives up");
    assert_eq!(
        output.status.code(),
        Some(255),
        "{}",
        combined_output(&output)
    );
    assert_eq!(written(&client)["state"], "lost");
    // The host ends it by itself.
    wait_gone(&pids);
    proxy.blackhole(false);
    let known = ended(&client, "lost");
    assert_eq!(
        (&known["state"], &known["stopped"]),
        (&"signalled".into(), &"connection-lost".into()),
        "{known}"
    );
}

#[cfg(feature = "bundled-plugin-ports")]
#[test]
fn gate14_a_host_that_restarts_forgets_no_command() {
    let Pair { mut host, client } = pair("restart", Role::Full);
    let (child, pids) = family(&client, "restarted");
    // The server is killed: it can't end anything itself.
    host.restart();
    wait_gone(&pids);
    let output = child.wait_with_output().expect("it gives up");
    assert_eq!(
        output.status.code(),
        Some(255),
        "{}",
        combined_output(&output)
    );
    let known = ended(&client, "restarted");
    assert!(
        known["state"] == "unknown" || known["stopped"] == "connection-lost",
        "{known}"
    );
}
