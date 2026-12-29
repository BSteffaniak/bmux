//! `bmux remote exec --terminal`: a command there on the terminal here.
use std::net::{Ipv6Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::commands::{Pair, ended, pair, wait_gone, written};
use crate::harness::{Client, Host, RemoteSettings, Role, STEP, Term, pair_only, reserve_udp_port};
use crate::support::combined_output;
use crate::udp_proxy::UdpProxy;
use crate::{ALIAS, DEVICE, signal};

/// Run by a shell, as a person does: it says bmux's own process id first, and
/// then the code it ended with and whether the terminal is as it was.
const SHELL: &str = r#"before=$(stty -g)
sh -c 'echo "bmux=$$."; exec "$0" "$@"' "$0" "$@"
code=$?
[ "$(stty -g)" = "$before" ] && echo "code=$code restored" || echo "code=$code changed""#;

/// Types into `bmux remote exec --terminal ARGS`.
fn exec(client: &Client, args: &[&str]) -> Term {
    let bmux = client.command(&[]);
    let bmux = bmux
        .get_program()
        .to_str()
        .expect("a UTF-8 path")
        .to_owned();
    let options = ["remote", "exec", "--terminal", "--result", "result.json"];
    let args = [&["-c", SHELL, &bmux][..], &options, args].concat();
    let mut environment: Vec<_> = client
        .command(&[])
        .get_envs()
        .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
        .collect();
    environment.push(("TERM".into(), Some("xterm-256color".into())));
    environment.push(("COLORTERM".into(), Some("truecolor".into())));
    Term::start(
        "remote-terminal",
        Path::new("/bin/sh"),
        &args,
        client.root(),
        &environment,
    )
}

fn number(term: &mut Term, name: &str) -> u32 {
    term.expect(&format!(r"{name}=(\d+)\."), STEP)[1]
        .parse()
        .expect("a number")
}

/// Waits for the end, and that the terminal is as it was.
fn code(term: &mut Term) -> i32 {
    let said = term.expect(r"code=(\d+) (\w+)", STEP);
    assert_eq!(said[2], "restored", "raw mode was left on");
    said[1].parse().expect("a code")
}

/// Shell code that has `typed` be what comes within 0.1 s, as far as it is not
/// read yet. The shell's own `read` won't do while sizes change: bash runs a trap
/// for WINCH only once something is typed, and dash loses what comes after a wait.
const TYPED: &str = r#"
nl='
'
typed() { typed=$(dd bs=999 count=1 2>/dev/null; echo .); typed=${typed%.}; }
"#;

/// A program that takes the whole screen, the mouse and the paste, draws its
/// size whenever it is told of one, has a child, and says what lines were typed.
const FULL_SCREEN: &str = r#"
trap 'drawn=' WINCH
stty raw -echo min 0 time 1
printf '\033[?1049h\033[?1000h\033[?2004h\033[?25l\033[>4;2m'
sleep 1000 & printf 'pid=%s. pid=%s.' $$ $!
while :; do
    size=$(stty size)
    if [ "$size" != "$drawn" ]; then
        drawn=$size
        printf '\033[H\033[2Jsize %s.' "$size"
    fi
    typed
    line=$line$typed
    case $line in *"$nl") printf 'got %s.' "${line%"$nl"}"; line=;; esac
done"#;

fn full_screen_script() -> String {
    format!("{TYPED}{FULL_SCREEN}")
}

fn full_screen(client: &Client, id: &str) -> (Term, u32, Vec<u32>) {
    let mut term = exec(
        client,
        &["--id", id, ALIAS, "sh", "-c", &full_screen_script()],
    );
    let bmux = number(&mut term, "bmux");
    let pids = vec![number(&mut term, "pid"), number(&mut term, "pid")];
    term.wait_text("size 30 100.", STEP);
    (term, bmux, pids)
}

/// Nothing the program there switched on is on any more.
fn assert_undone(term: &Term) {
    for undo in [
        "\x1b[?1049l",
        "\x1b[?1000l",
        "\x1b[?2004l",
        "\x1b[?25h",
        "\x1b[>4m",
    ] {
        assert!(
            term.raw_contains(undo.as_bytes()),
            "{} is missing",
            undo.escape_debug()
        );
    }
}

#[test]
fn gate15_a_command_has_the_terminal_here() {
    let Pair { host, client } = pair("term", Role::Full);
    let script = r#"echo "$TERM $COLORTERM $(stty size)"; echo no >&2
stty -icanon min 0 time 1
while :; do
    typed
    line=$line$typed now=$(stty size)
    [ "$now" = "$was" ] || echo "now $now"
    was=$now
    case $line in *"$nl") echo "got $line"; exit 7;; esac
done"#;
    let script = &format!("{TYPED}{script}");
    let mut term = exec(&client, &["--id", "one", ALIAS, "sh", "-c", script]);
    term.wait_text("xterm-256color truecolor 30 100", STEP);
    term.wait_text("no", STEP);
    for (columns, rows) in [(1, 1), (300, 90), (41, 7)] {
        term.resize(columns, rows);
        term.expect(&format!("now {rows} {columns}\r"), STEP);
    }
    term.write(b"word\r");
    term.expect("got word", STEP);
    assert_eq!(code(&mut term), 7);
    let said = written(&client);
    assert_eq!(
        (&said["state"], &said["code"]),
        (&"exited".into(), &7.into()),
        "{said}"
    );
    // On record as every command, and its id runs once.
    let log = host.ok(&["remote", "log", "--json"], "read the audit log");
    assert!(log.contains("exited with 7"), "{log}");
    let mut again = exec(&client, &["--id", "one", ALIAS, "true"]);
    assert_eq!(code(&mut again), 255);
    assert_eq!(written(&client)["why"], "id-used");
    // So is the right to it.
    host.ok(&["remote", "role", DEVICE, "view-only"], "forbid it");
    let mut refused = exec(&client, &[ALIAS, "touch", "made"]);
    assert_eq!(code(&mut refused), 255);
    assert_eq!(written(&client)["why"], "not-allowed");
    assert!(!host.env.root().join("home/made").exists());
    // What the list says of that is what the host said.
    let hosts = client.run(&["remote", "hosts", "--check", "--json"]);
    let hosts: Value = serde_json::from_slice(&hosts.stdout).expect("the hosts are JSON");
    let listed = &hosts["hosts"][0];
    assert_eq!(
        (&listed["role"], &listed["may_run"], &listed["terminal"]),
        (&"view-only".into(), &false.into(), &true.into()),
        "{listed}"
    );
}

#[test]
fn gate15_without_a_terminal_here_there_is_none_there() {
    let Pair {
        host: _host,
        client,
    } = pair("term-no", Role::Full);
    let run = client.run(&[
        "remote",
        "exec",
        "--terminal",
        "--result",
        "result.json",
        ALIAS,
        "touch",
        "made",
    ]);
    assert_eq!(run.status.code(), Some(255), "{}", combined_output(&run));
    let said = written(&client);
    assert_eq!(
        (&said["state"], &said["why"]),
        (&"not-started".into(), &"no-terminal".into()),
        "{said}"
    );
}

#[test]
fn gate15_a_bmux_that_was_stopped_takes_the_terminal_again() {
    let Pair {
        host: _host,
        client,
    } = pair("term-stop", Role::Full);
    let bmux = client.command(&[]);
    let mut environment: Vec<_> = bmux
        .get_envs()
        .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
        .collect();
    environment.push(("TERM".into(), Some("xterm-256color".into())));
    environment.push(("PS1".into(), Some("$ ".into())));
    environment.push(("THE_BMUX".into(), Some(bmux.get_program().to_owned())));
    environment.push(("THE_PROGRAM".into(), Some(full_screen_script().into())));
    // A shell with jobs, as a person has.
    let mut term = Term::start(
        "remote-terminal-stopped",
        Path::new("/bin/sh"),
        &["-i"],
        client.root(),
        &environment,
    );
    let line = format!(
        "sh -c 'echo \"bmux=$$.\"; exec \"$THE_BMUX\" remote exec --terminal {ALIAS} \
         sh -c \"$THE_PROGRAM\"'\n"
    );
    term.write(line.as_bytes());
    let bmux = number(&mut term, "bmux");
    let pids = [number(&mut term, "pid"), number(&mut term, "pid")];
    term.expect(r"size 30 100\.", STEP);
    signal(bmux, "STOP");
    term.expect("[Ss]topped", STEP);
    // The shell takes the terminal for itself, and it gets another size.
    term.write(b"stty sane; echo ready=$((40 + 2)).\n");
    term.expect(r"ready=42\.", STEP);
    term.resize(80, 20);
    term.write(b"fg\n");
    term.expect(r"size 20 80\.", STEP);
    // Raw again: Ctrl-C is a byte for the program there.
    term.write(b"\x03c\n");
    term.expect(r"got \x03c\.", STEP);
    signal(bmux, "TERM");
    wait_gone(&pids);
}

#[test]
fn gate15_what_is_typed_is_for_the_program_there() {
    let Pair {
        host: _host,
        client,
    } = pair("term-keys", Role::Full);
    // A flood, and Ctrl-C ends it there; the shell there goes on.
    let mut term = exec(&client, &[ALIAS, "sh", "-i"]);
    term.write(b"yes flood\r");
    term.expect("flood\r\nflood\r\n", STEP);
    std::thread::sleep(Duration::from_millis(500));
    let typed = Instant::now();
    term.write(b"\x03");
    term.write(b"echo still $((40 + 2))\r");
    term.expect("still 42", STEP);
    assert!(
        typed.elapsed() < Duration::from_secs(5),
        "Ctrl-C took {:?}",
        typed.elapsed()
    );
    // A wide paste arrives whole.
    term.write(b"stty -echo raw; head -c 300000 | cksum; stty sane; echo done.\r");
    term.expect("raw; head[^\n]*\n", STEP);
    std::thread::sleep(Duration::from_millis(300));
    term.write(&[b'x'; 300_000]);
    // `cksum` of 300 000 times `x`.
    let said = term.expect(r"(\d+) 300000", STEP);
    let expected = std::process::Command::new("sh")
        .args(["-c", "head -c 300000 /dev/zero | tr '\\0' x | cksum"])
        .output()
        .expect("run cksum");
    let expected = String::from_utf8_lossy(&expected.stdout).into_owned();
    assert_eq!(format!("{} 300000\n", said[1]), expected);
    term.expect(r"done\.\r", STEP);
    term.write(b"exit 3\r");
    assert_eq!(code(&mut term), 3);
}

#[test]
fn gate15_a_killed_bmux_here_ends_the_program_there() {
    let Pair {
        host: _host,
        client,
    } = pair("term-kill", Role::Full);
    // Asked to end, it leaves the terminal as it was.
    for name in ["TERM", "QUIT"] {
        let (mut term, bmux, pids) = full_screen(&client, name);
        signal(bmux, name);
        assert_eq!(code(&mut term), 129, "{}", term.text());
        assert_undone(&term);
        wait_gone(&pids);
        assert_eq!(ended(&client, name)["stopped"], "asked");
    }

    // Killed, it can't; the program there ends all the same.
    let (_term, bmux, pids) = full_screen(&client, "killed");
    signal(bmux, "KILL");
    wait_gone(&pids);
    let known = ended(&client, "killed");
    assert_eq!(known["stopped"], "connection-lost", "{known}");

    // So it does when its terminal is closed.
    let (term, _, pids) = full_screen(&client, "closed");
    drop(term);
    wait_gone(&pids);
}

#[cfg(feature = "bundled-plugin-ports")]
#[test]
fn gate15_a_killed_host_gives_the_terminal_back() {
    let Pair { mut host, client } = pair("term-host", Role::Full);
    let (mut term, _, pids) = full_screen(&client, "restarted");
    host.restart();
    wait_gone(&pids);
    assert_eq!(code(&mut term), 255, "{}", term.text());
    assert_undone(&term);
    assert_eq!(written(&client)["state"], "lost");
}

#[test]
fn gate15_a_silent_host_leaves_no_dead_terminal() {
    // The proxy is the only path, as in gate 4.
    let host_port = reserve_udp_port();
    let proxy = UdpProxy::start(
        SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        SocketAddr::from(([127, 0, 0, 1], host_port)),
    );
    let mut settings = RemoteSettings::loopback_host(host_port);
    settings.external_addrs = vec![proxy.addr()];
    let host = Host::start("term-lost-h", settings);
    let client = Client::new(
        "term-lost-c",
        &RemoteSettings {
            bind_addr: Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))),
            ..RemoteSettings::default()
        },
    );
    pair_only(&host, &client, ALIAS, DEVICE, Role::Full);

    // A break: it is said, and what was typed meanwhile is not lost. Then the
    // program draws itself again.
    let (mut term, _, pids) = full_screen(&client, "lost");
    proxy.blackhole(true);
    term.wait_text("does not answer", STEP);
    term.write(b"typed meanwhile\n");
    proxy.blackhole(false);
    term.expect("answers again", STEP);
    term.expect(
        r"(?s)got typed meanwhile\..*size 30 100\.|size 30 100\..*got typed meanwhile\.",
        STEP,
    );

    // The next one is not waited for.
    proxy.blackhole(true);
    term.wait_text("does not answer", STEP);
    term.write(b"\x03");
    assert_eq!(code(&mut term), 255, "{}", term.text());
    assert_undone(&term);
    assert_eq!(written(&client)["state"], "lost");
    wait_gone(&pids);
}
