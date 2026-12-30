//! End-to-end checks of `bmux drive`: a program started in its own server,
//! driven with input, observed after it settles, checked with `expect`,
//! linted when it exits, and its recorded script replayed at two sizes.
#![cfg(all(unix, feature = "bundled-plugin-playbook"))]

#[path = "support/stable_executable.rs"]
mod stable_executable;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// The program under test: a prompt that echoes one line, then leaves the
/// alternate screen on when it exits (a bug lint must report).
const PROGRAM: &str =
    r#"printf '\033[?1049hready> '; read line; printf 'got %s\n' "$line"; read rest"#;

struct Home {
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let id = switchy_uuid::Uuid::new_v4().simple();
        let root = bmux_test_tmp::root().join(format!("bdi-{}", &id[..8]));
        for dir in ["config", "runtime", "data", "state", "logs", "drive"] {
            std::fs::create_dir_all(root.join(dir)).expect("create test directory");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(root.join(dir), std::fs::Permissions::from_mode(0o700))
                    .expect("make test directory private");
            }
        }
        Self { root }
    }

    fn drive(&self, args: &[&str]) -> Output {
        // macOS makes a pipe and keeps it from other programs in two steps, so a program started
        // between them by another thread keeps this one's output open. A drive session's server
        // would for as long as it runs. Programs start one at a time, and run together.
        static STARTING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let mut command = Command::new(stable_executable::cargo_bin(env!("CARGO_BIN_EXE_bmux")));
        command
            .arg("drive")
            .args(args)
            .current_dir(&self.root)
            .env("BMUX_CONFIG_DIR", self.root.join("config"))
            .env("BMUX_RUNTIME_DIR", self.root.join("runtime"))
            .env("BMUX_DATA_DIR", self.root.join("data"))
            .env("BMUX_STATE_DIR", self.root.join("state"))
            .env("BMUX_LOG_DIR", self.root.join("logs"))
            .env("BMUX_DRIVE_HOME", self.root.join("drive"))
            .env("BMUX_LOG_LEVEL", "error")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let starting = STARTING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let child = command.spawn().expect("run bmux drive");
        drop(starting);
        child.wait_with_output().expect("run bmux drive")
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        // Before the subcommand: after `--`, a flag belongs to the program.
        let mut args = args.to_vec();
        args.insert(0, "--json");
        let output = self.drive(&args);
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "bmux drive {args:?} printed no JSON ({error}): stdout {} stderr {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // Stop anything a failed test left running, then remove its files.
        let _ = self.drive(&["stop", "--no-screen"]);
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

#[test]
fn drive_acts_observes_lints_and_replays() {
    let home = Home::new();

    let start = home.json(&[
        "start", "--name", "prompt", "--size", "60x10", "--", "sh", "-c", PROGRAM,
    ]);
    assert_eq!(start["ok"], true, "{start:#}");
    // Each action reports once the program has settled, which is a quiet window, not the
    // outcome this test needs: on a loaded machine (and without CPU accounting, as on
    // macOS) the shell may not have drawn yet. Wait for the outcome itself, as the drive
    // guide tells agents to.
    let ready = home.json(&["wait", "--text", "ready>"]);
    assert_eq!(ready["ok"], true, "{ready:#}");
    assert_eq!(ready["screen"]["alternate_screen"], true, "{ready:#}");

    let typed = home.json(&["type", "hello world", "--enter"]);
    assert_eq!(typed["ok"], true, "{typed:#}");
    let got = home.json(&["wait", "--text", "got hello world"]);
    assert_eq!(got["ok"], true, "{got:#}");
    // Reports list the rows changed since the previous report: the reply's rows are in
    // the `type` report, or in the wait's when the shell answered after typing settled.
    let changed = |report: &serde_json::Value| {
        report["screen"]["changed_rows"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    };
    assert!(changed(&typed) || changed(&got), "{typed:#}\n{got:#}");

    assert!(
        home.drive(&["expect", "--text", "got hello world"])
            .status
            .success()
    );
    let failed = home.drive(&["expect", "--text", "not on screen"]);
    assert_eq!(failed.status.code(), Some(1));

    let last_line = home.json(&["type", "", "--enter"]);
    let ended = home.json(&["wait", "--exit"]);
    assert_eq!(ended["settled"]["state"], "exited", "{ended:#}");
    assert_eq!(ended["settled"]["exit_code"], 0, "{ended:#}");
    // The exit's lint findings come with whichever report first saw the exit.
    let new: Vec<&str> = [&last_line, &ended]
        .into_iter()
        .filter_map(|report| report["new_findings"].as_array())
        .flatten()
        .filter_map(|finding| finding["id"].as_str())
        .collect();
    assert!(
        new.contains(&"left-on:alternate screen"),
        "{last_line:#}\n{ended:#}"
    );

    let stopped = home.json(&["stop"]);
    let script = stopped["script"]
        .as_str()
        .expect("stop reports the script")
        .to_owned();
    assert!(script.contains("type 'hello world' --enter"), "{script}");
    assert!(
        script.contains("expect --text 'got hello world'"),
        "{script}"
    );
    assert!(
        !script.contains("not on screen"),
        "failed checks are not recorded: {script}"
    );
    assert!(
        home.drive(&["list"])
            .stdout
            .starts_with(b"no drive sessions"),
        "stop removes the session"
    );

    let file = home.path().join("prompt.drive");
    std::fs::write(&file, &script).expect("save script");
    let replay = home.drive(&[
        "run",
        file.to_str().expect("utf-8 path"),
        "--size",
        "60x10,30x6",
    ]);
    let report = String::from_utf8_lossy(&replay.stdout);
    assert!(replay.status.success(), "{report}");
    assert!(
        report.contains("PASS at 60x10") && report.contains("PASS at 30x6"),
        "{report}"
    );
}

/// A session's server, stopped and continued as by a machine too busy to run it.
struct Server(String);

impl Server {
    fn start(home: &Home) -> Self {
        let started = home.drive(&[
            "start",
            "--name",
            "late",
            "--no-screen",
            "--",
            "sh",
            "-c",
            PROGRAM,
        ]);
        assert!(started.status.success(), "{}", shown(&started));
        let pid = std::fs::read_to_string(home.path().join("drive/late/sb/r/server.pid"))
            .expect("the session server's pid");
        Self(pid.trim().to_owned())
    }

    fn signal(&self, name: &str) {
        let sent = Command::new("kill")
            .args([name, &self.0])
            .status()
            .expect("run kill");
        assert!(sent.success(), "kill {name}");
    }
}

fn shown(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// One answer slower than the configured 5 seconds does not end a wait that has time left.
#[test]
fn a_wait_outlasts_a_server_that_answers_late() {
    let home = Home::new();
    let server = Server::start(&home);
    server.signal("-STOP");
    let waited = std::thread::scope(|scope| {
        let wait = scope
            .spawn(|| home.drive(&["wait", "--text", "ready>", "--timeout", "60", "--no-screen"]));
        std::thread::sleep(Duration::from_secs(8));
        server.signal("-CONT");
        wait.join().expect("wait for the text")
    });
    assert!(waited.status.success(), "{}", shown(&waited));
}

/// A server that stops answering for good ends a wait soon after the wait's own deadline,
/// not a whole timeout after the last request.
#[test]
fn a_wait_ends_at_its_deadline_when_the_server_never_answers() {
    let home = Home::new();
    let server = Server::start(&home);
    let started = Instant::now();
    let (waited, took) = std::thread::scope(|scope| {
        let wait = scope.spawn(|| {
            let waited = home.drive(&["wait", "--text", "never", "--timeout", "40", "--no-screen"]);
            (waited, started.elapsed())
        });
        std::thread::sleep(Duration::from_secs(30));
        server.signal("-STOP");
        let ended = wait.join();
        server.signal("-CONT");
        ended.expect("wait for the text")
    });
    assert!(!waited.status.success(), "{}", shown(&waited));
    // The request the server leaves unanswered at 30 seconds ends at the deadline, 40. If
    // that was the one for the title, which may fail, the wait then asks what the program is
    // doing: two more requests of the configured 5 seconds, so 50 at most. With the whole
    // timeout for each request it would end at 30 + 40 = 70 or later.
    assert!(
        (Duration::from_secs(40)..Duration::from_secs(60)).contains(&took),
        "took {took:?}: {}",
        shown(&waited)
    );
}

#[test]
fn drive_refuses_a_home_other_users_can_write() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = Home::new();
    let drive = home.path().join("drive");
    // An owned home with a looser mode is tightened, not refused.
    std::fs::set_permissions(&drive, std::fs::Permissions::from_mode(0o755))
        .expect("loosen drive home");
    let listed = home.drive(&["list"]);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let mode = std::fs::metadata(&drive)
        .expect("drive home")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    // A home anyone can write (as a squatted one in a shared temp directory)
    // is refused on every command.
    std::fs::set_permissions(&drive, std::fs::Permissions::from_mode(0o777))
        .expect("open drive home");
    for args in [&["list"][..], &["look", "-s", "missing"][..]] {
        let output = home.drive(args);
        assert!(!output.status.success(), "{args:?} must fail");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("not private"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    std::fs::set_permissions(&drive, std::fs::Permissions::from_mode(0o700))
        .expect("restore drive home");
}

/// A session started for a process ends with it, however that process ends:
/// a killed test runs none of its cleanup.
#[test]
fn a_session_ends_when_its_owner_is_killed() {
    let home = Home::new();
    let mut owner = Command::new("sleep").arg("600").spawn().expect("an owner");
    let owner_pid = owner.id().to_string();
    let program_file = home.path().join("program");
    let program = format!("echo $$ > '{}'; exec sleep 600", program_file.display());
    let start = home.json(&[
        "start",
        "--name",
        "owned",
        "--owner-pid",
        &owner_pid,
        "--",
        "sh",
        "-c",
        &program,
    ]);
    assert_eq!(start["ok"], true, "{start:#}");
    let server = pid_in(&server_metadata(&home.path().join("drive")));
    bmux_test_support::wait::until("the program to start", || {
        std::fs::read_to_string(&program_file).is_ok_and(|pid| pid.ends_with('\n'))
    });
    let program: libc::pid_t = std::fs::read_to_string(&program_file)
        .expect("the program's id")
        .trim()
        .parse()
        .expect("a process id");
    // It stays for as long as its owner does.
    std::thread::sleep(Duration::from_secs(2));
    assert!(alive(server) && alive(program), "the owner still runs");

    owner.kill().expect("kill the owner");
    owner.wait().expect("the owner's exit");
    bmux_test_support::wait::until("the server to end", || !alive(server));
    bmux_test_support::wait::until("the program to end", || !alive(program));
}

fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// The metadata file of the one server running under `directory`.
fn server_metadata(directory: &Path) -> PathBuf {
    let mut directories = vec![directory.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).expect("a drive directory") {
            let entry = entry.expect("an entry");
            if entry.file_name() == "server-meta.json" {
                return entry.path();
            }
            if entry.file_type().expect("its type").is_dir() {
                directories.push(entry.path());
            }
        }
    }
    panic!("no server metadata");
}

fn pid_in(metadata: &Path) -> libc::pid_t {
    let metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(metadata).expect("server metadata"))
            .expect("server metadata is JSON");
    metadata["pid"]
        .as_i64()
        .and_then(|pid| pid.try_into().ok())
        .expect("a process id")
}

/// Echoes numbers as told, one command per line: enough output to pass a small capture limit.
const NUMBERS: &str = r#"stty -echo; echo up; while read -r what count tag; do
case $what in
    numbers) seq 1 "$count";;
    bad) printf '\377\n';;
    quit) exit 3;;
esac
echo "done $tag"
done"#;

/// Type a command, wait for the program's answer, and return both reports.
fn number(home: &Home, command: &str, tag: &str) -> [serde_json::Value; 2] {
    let typed = home.json(&["type", &format!("{command} {tag}"), "--enter"]);
    let shown = home.json(&["wait", "--text", &format!("done {tag}")]);
    for report in [&typed, &shown] {
        assert_eq!(report["ok"], true, "{report:#}");
    }
    [typed, shown]
}

fn notes(reports: &[serde_json::Value]) -> String {
    reports
        .iter()
        .filter_map(|report| report["notes"].as_array())
        .flatten()
        .filter_map(|note| note.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn capture_read(reports: &[serde_json::Value]) -> u64 {
    reports
        .iter()
        .map(|report| {
            report["output"]["capture_bytes_read"]
                .as_u64()
                .expect("each action reports what it read")
        })
        .sum()
}

#[test]
fn a_program_outlives_its_capture_limit_and_each_action_reads_only_new_output() {
    let home = Home::new();
    let start = home.json(&[
        "start",
        "--name",
        "numbers",
        "--capture-limit",
        "64KiB",
        "--",
        "sh",
        "-c",
        NUMBERS,
    ]);
    assert_eq!(start["ok"], true, "{start:#}");
    assert_eq!(home.json(&["wait", "--text", "up"])["ok"], true);

    let before = number(&home, "numbers 5", "small-1");
    assert!(!notes(&before).contains("capture"), "{before:#?}");
    // About 56 KB: past three quarters of the limit, and not past the limit.
    let near = number(&home, "numbers 9500", "near");
    assert!(notes(&near).contains("three quarters"), "{near:#?}");
    // Several times the limit.
    let past = number(&home, "numbers 60000", "past");
    assert!(notes(&past).contains("dropped its oldest"), "{past:#?}");

    // The program goes on, an action costs what the program wrote for it, and the
    // warnings are not repeated.
    let after = number(&home, "numbers 5", "small-2");
    assert!(!notes(&after).contains("capture"), "{after:#?}");
    assert!(
        capture_read(&after) <= capture_read(&before) + 1024,
        "before {before:#?}\nafter {after:#?}"
    );
    assert!(capture_read(&after) > 0, "{after:#?}");

    // Problems after the limit are still found.
    let bad = number(&home, "bad 0", "bad");
    assert!(
        bad.iter()
            .filter_map(|report| report["new_findings"].as_array())
            .flatten()
            .any(|finding| finding["id"] == "invalid-utf8"),
        "{bad:#?}"
    );

    // Each action that lost output says so, not only the first.
    let tail = number(&home, "numbers 40000", "tail");
    assert!(notes(&tail).contains("neither counted nor"), "{tail:#?}");
    let history = home.json(&["look", "--history", "3"]);
    assert_eq!(
        history["history"]["lines"],
        serde_json::json!(["39999", "40000", "done tail"]),
        "{history:#}"
    );

    // Nothing calls the cut capture whole.
    let lint = home.json(&["lint"]);
    assert_eq!(lint["lint"]["truncated"], true, "{lint:#}");
    assert!(
        notes(std::slice::from_ref(&lint)).contains("dropped its oldest"),
        "{lint:#}"
    );

    home.json(&["type", "quit", "--enter"]);
    let ended = home.json(&["wait", "--exit"]);
    assert_eq!(ended["settled"]["state"], "exited", "{ended:#}");
    assert_eq!(ended["settled"]["exit_code"], 3, "{ended:#}");
    let stopped = home.json(&["stop"]);
    assert_eq!(stopped["lint"]["truncated"], true, "{stopped:#}");
    let script = stopped["script"].as_str().expect("stop reports the script");
    assert!(script.contains("--capture-limit 65536"), "{script}");
}

/// A bmux of its own inside a driven terminal, with its own directories and server.
struct NestedBmux<'a> {
    home: &'a Home,
    env: Vec<(String, String)>,
}

impl<'a> NestedBmux<'a> {
    fn start(home: &'a Home, config: &str) -> Self {
        let root = home.path().join("ui");
        let mut env = vec![("BMUX_NO_BASE_CONFIG".to_owned(), "1".to_owned())];
        for name in ["config", "data", "runtime", "state", "log"] {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).expect("create nested bmux directory");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("make nested bmux directory private");
            env.push((
                format!("BMUX_{}_DIR", name.to_uppercase()),
                dir.display().to_string(),
            ));
        }
        std::fs::write(root.join("config/bmux.toml"), config).expect("write nested config");
        std::fs::write(
            root.join("state/start.json"),
            r#"{"on_launch": "continue"}"#,
        )
        .expect("write it");
        let nested = Self { home, env };

        let bmux = stable_executable::cargo_bin(env!("CARGO_BIN_EXE_bmux"));
        let bmux = bmux.to_str().expect("utf-8 path");
        let mut args = vec!["start", "--name", "ui", "--size", "100x30"];
        let pairs: Vec<String> = nested
            .env
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .chain(["SHELL=/bin/sh".to_owned()])
            .collect();
        for pair in &pairs {
            args.extend(["--env", pair]);
        }
        args.extend(["--timeout", "120", "--", bmux]);
        args.extend(["--runtime", "default", "--target", "local"]);
        nested.act(&args);
        // Typing before the first pane shows its prompt would be lost.
        nested.act(&["wait", "--text", r"\$ ", "--timeout", "120"]);
        nested
    }

    #[track_caller]
    fn act(&self, args: &[&str]) {
        let report = self.home.json(args);
        assert_eq!(report["ok"], true, "{args:?}: {report:#}");
    }

    /// Runs `command` in the focused pane until `shown` is on the screen.
    #[track_caller]
    fn run(&self, command: &str, shown: &str) {
        self.act(&["type", command, "--enter"]);
        self.act(&["wait", "--text", shown, "--timeout", "60"]);
    }
}

impl Drop for NestedBmux<'_> {
    fn drop(&mut self) {
        let _ = self.home.drive(&["stop", "--no-screen"]);
        let _ = Command::new(stable_executable::cargo_bin(env!("CARGO_BIN_EXE_bmux")))
            .args([
                "--runtime",
                "default",
                "--target",
                "local",
                "server",
                "stop",
            ])
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .output();
    }
}

/// A new user, with an empty configuration, leaves with the documented key.
#[test]
fn the_prefix_detaches_with_an_empty_configuration() {
    let home = Home::new();
    let ui = NestedBmux::start(&home, "");
    // The help names the key.
    ui.act(&["press", "C-a", "?"]);
    ui.act(&["wait", "--text", "Ctrl-A d to detach", "--timeout", "60"]);
    ui.act(&["press", "Escape"]);
    ui.act(&["wait", "--gone", "Attach Help", "--timeout", "60"]);
    // Pressed twice, it reaches the program once: `od` prints the byte.
    ui.act(&["type", "head -n1 | od -An -tx1", "--enter"]);
    ui.act(&["press", "C-a", "C-a", "x", "Enter"]);
    ui.act(&["wait", "--text", "01 +78 +0a", "--timeout", "60"]);
    ui.act(&["press", "C-a", "d"]);
    ui.act(&["wait", "--exit", "--timeout", "60"]);
    ui.act(&["expect", "--exit-code", "0"]);
}

/// A is on the left, B is above C on the right, and the tmux profile's arrow keys go
/// where they point.
#[test]
fn arrow_keys_focus_the_pane_on_that_side() {
    let home = Home::new();
    let ui = NestedBmux::start(
        &home,
        "[composition]\nactive_profile = \"tmux_compat\"\n\
         [general]\ndefault_shell = \"/bin/sh\"\n",
    );
    // Each pane's shell knows the pane's name; what it prints says who had focus. The
    // name is not in the typed line, so the line itself never matches.
    ui.run("P=A; echo is-$P", "is-A");
    ui.act(&["press", "C-b", "%"]);
    ui.run("P=B; echo is-$P", "is-B");
    ui.act(&["press", "C-b", "\""]);
    ui.run("P=C; echo is-$P", "is-C");

    for (step, (key, pane)) in [
        ("Left", "A"),
        // At the edge focus stays.
        ("Left", "A"),
        // C had focus last.
        ("Right", "C"),
        ("Up", "B"),
        ("Left", "A"),
        ("Right", "B"),
        ("Down", "C"),
        // `next` goes round.
        ("o", "A"),
    ]
    .into_iter()
    .enumerate()
    {
        ui.act(&["press", "C-b", key]);
        ui.run(&format!("echo {step}-$P"), &format!("{step}-{pane}"));
    }
}

/// Start a program that sets `modes` and then prints each byte it reads, visibly.
fn start_echo(home: &Home, name: &str, modes: &str) {
    let program = format!("stty raw -echo; printf '{modes}ready '; exec cat -t");
    let start = home.json(&[
        "start", "--name", name, "--size", "300x10", "--env", "LC_ALL=C", "--", "sh", "-c",
        &program,
    ]);
    assert_eq!(start["ok"], true, "{start:#}");
    assert_eq!(home.json(&["wait", "--text", "ready"])["ok"], true);
}

/// Replay the script of the one session, which must find the same input again, and stop it.
fn replay_and_stop(home: &Home) {
    let stopped = home.json(&["stop"]);
    assert_eq!(stopped["ok"], true, "{stopped:#}");
    let file = home.path().join("replay.drive");
    std::fs::write(&file, stopped["script"].as_str().expect("the script")).expect("save script");
    let replay = home.drive(&["run", file.to_str().expect("utf-8 path")]);
    assert!(replay.status.success(), "{}", shown(&replay));
}

/// What a program reads for each key, by the kitty keyboard flags it set.
#[test]
fn keys_arrive_as_the_program_asked_for_them() {
    let home = Home::new();
    for (flags, keyboard, input) in [
        (0, None, "aA^M^I^M^[[A^H^[^["),
        (
            1,
            Some("disambiguate"),
            "aA^[[13;2u^[[105;5u^[[57414u^[[A^[[127;5u^[[27;3u",
        ),
        (
            2,
            Some("events"),
            "a^[[97;1:3uA^[[97;2:3u^M^[[13;2:3u^I^[[105;5:3u^M^[[A^[[1;1:3A^H^[[127;5:3u^[^[^[[27;3:3u",
        ),
        (4, Some("alternates"), "aA^M^I^M^[[A^H^[^["),
        (
            8,
            Some("all-keys"),
            "^[[97u^[[97;2u^[[13;2u^[[105;5u^[[57414u^[[A^[[127;5u^[[27;3u",
        ),
        (16, Some("text"), "aA^M^I^M^[[A^H^[^["),
        (
            31,
            Some("disambiguate+events+alternates+all-keys+text"),
            "^[[97;;97u^[[97;1:3u^[[97:65;2;65u^[[97:65;2:3u^[[13;2u^[[13;2:3u\
             ^[[105;5u^[[105;5:3u^[[57414u^[[57414;1:3u^[[A^[[1;1:3A\
             ^[[127;5u^[[127;5:3u^[[27;3u^[[27;3:3u",
        ),
    ] {
        start_echo(&home, "keys", &format!("\\033[>{flags}u"));
        let pressed = home.json(&[
            "press",
            "a",
            "S-a",
            "S-Enter",
            "C-i",
            "KPEnter",
            "Up",
            "C-Backspace",
            "M-Esc",
        ]);
        assert_eq!(pressed["ok"], true, "{pressed:#}");
        let expected = format!("ready {input}");
        let found = home.json(&["expect", "--text", &expected]);
        assert_eq!(found["ok"], true, "flags {flags}: {found:#}");
        let all = notes(std::slice::from_ref(&pressed));
        // Only escape codes tell these keys apart.
        let distinct = flags & (1 | 8) != 0;
        for pair in ["S-Enter arrives as Enter", "C-i arrives as Tab"] {
            assert_eq!(all.contains(pair), !distinct, "flags {flags}: {all}");
        }
        let look = String::from_utf8(home.drive(&["look"]).stdout).expect("utf-8 report");
        match keyboard {
            Some(names) => assert!(
                look.contains(&format!("keyboard kitty {names}\n")),
                "{look}"
            ),
            None => assert!(!look.contains("keyboard"), "{look}"),
        }
        replay_and_stop(&home);
    }
}

#[test]
fn each_key_is_encoded_for_the_modes_at_that_moment() {
    let home = Home::new();
    // The first key makes the program ask for kitty keys and application cursor keys.
    let program = "stty raw -echo; printf 'ready '; dd bs=1 count=1 >/dev/null 2>&1; \
                   printf '\\033[>1u\\033[?1h\\033='; exec cat -t";
    let start = home.json(&["start", "--name", "modes", "--", "sh", "-c", program]);
    assert_eq!(start["ok"], true, "{start:#}");
    assert_eq!(home.json(&["wait", "--text", "ready"])["ok"], true);
    let pressed = home.json(&["press", "x", "S-Enter", "Up", "KP5"]);
    assert_eq!(pressed["screen"]["modes"]["kitty_keyboard"], 1);
    assert_eq!(pressed["screen"]["modes"]["application_keypad"], true);
    let found = home.json(&["expect", "--text", "ready ^[[13;2u^[OA5"]);
    assert_eq!(found["ok"], true, "{found:#}");
}

/// What a program reads for the mouse, by the encoding it set.
#[test]
fn the_mouse_arrives_in_the_programs_encoding_with_its_modifiers() {
    let home = Home::new();
    for (name, mode, input) in [
        ("x10", "", "^[[M0M-^D#^[[M3M-^D#^[[MGM-^D#^[[MdM-^D#"),
        (
            "utf8",
            "\\033[?1005h",
            "^[[M0M-BM-^D#^[[M3M-BM-^D#^[[MGM-BM-^D#^[[MdM-BM-^D#",
        ),
        (
            "sgr",
            "\\033[?1006h",
            "^[[<16;100;3M^[[<16;100;3m^[[<39;100;3M^[[<68;100;3M",
        ),
        (
            "urxvt",
            "\\033[?1015h",
            "^[[48;100;3M^[[51;100;3M^[[71;100;3M^[[100;100;3M",
        ),
    ] {
        start_echo(&home, "mouse", &format!("\\033[?1003h{mode}"));
        for command in [
            &["click", "3", "100", "--ctrl"][..],
            &["hover", "3", "100", "--shift"],
            &["scroll", "up", "--at", "3", "100", "--shift"],
        ] {
            let report = home.json(command);
            assert_eq!(report["ok"], true, "{report:#}");
            assert_eq!(report["screen"]["modes"]["mouse_encoding"], name);
        }
        let found = home.json(&["expect", "--text", &format!("ready {input}")]);
        assert_eq!(found["ok"], true, "{name}: {found:#}");
        replay_and_stop(&home);
    }
    // A program that asked for clicks alone hears no hover.
    start_echo(&home, "clicks", "\\033[?1000h\\033[?1006h");
    let hover = home.json(&["hover", "3", "4"]);
    assert_eq!(hover["ok"], false, "{hover:#}");
    assert!(
        notes(std::slice::from_ref(&hover)).contains("nothing was sent"),
        "{hover:#}"
    );
}

/// A started session whose program says its process id and does not mind losing its terminal.
struct Stubborn {
    server: libc::pid_t,
    program: libc::pid_t,
    directory: PathBuf,
}

impl Stubborn {
    fn start(home: &Home, options: &[&str]) -> Self {
        let file = home.path().join("program");
        let program = format!(
            "trap '' HUP; echo $$ > '{}'; echo up; while :; do sleep 1; done",
            file.display()
        );
        let mut start = vec!["start", "--name", "stubborn"];
        start.extend(options);
        start.extend(["--", "sh", "-c", &program]);
        let started = home.json(&start);
        assert_eq!(started["ok"], true, "{started:#}");
        assert_eq!(home.json(&["wait", "--text", "up"])["ok"], true);
        let directory = home.path().join("drive/stubborn");
        Self {
            server: pid_in(&server_metadata(&directory)),
            program: std::fs::read_to_string(&file)
                .expect("the program's id")
                .trim()
                .parse()
                .expect("a process id"),
            directory,
        }
    }

    fn signal_server(&self, signal: libc::c_int) {
        // SAFETY: the server this test started, which is not collected before it is gone.
        assert_eq!(unsafe { libc::kill(self.server, signal) }, 0);
    }

    fn kill_server(&self) {
        self.signal_server(libc::SIGKILL);
        bmux_test_support::wait::until("the server to end", || !alive(self.server));
    }

    /// Write another process id into the session's files, as if the server had had it.
    fn change_server(&self, change: impl Fn(&mut serde_json::Value), pid: u32) {
        let edit = |path: &Path, change: &dyn Fn(&mut serde_json::Value)| {
            let mut value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).expect("a session file"))
                    .expect("JSON");
            change(&mut value);
            std::fs::write(path, value.to_string()).expect("write the session file");
        };
        edit(&self.directory.join("session.json"), &change);
        edit(&server_metadata(&self.directory), &|metadata| {
            metadata["pid"] = pid.into();
        });
    }
}

fn assert_has_script(report: &serde_json::Value) {
    let script = report["script"].as_str().expect("the script from disk");
    assert!(script.contains("wait --text up"), "{script}");
}

#[test]
fn stop_ends_a_server_that_hangs_and_its_program() {
    let home = Home::new();
    let session = Stubborn::start(&home, &[]);
    session.signal_server(libc::SIGSTOP);
    let stopped = home.json(&["stop"]);
    assert_eq!(stopped["ok"], true, "{stopped:#}");
    let notes = notes(std::slice::from_ref(&stopped));
    assert!(notes.contains("did not answer"), "{notes}");
    assert!(notes.contains("ended with a signal"), "{notes}");
    assert_has_script(&stopped);
    assert!(!alive(session.server), "the server ended");
    assert!(!alive(session.program), "the program ended");
    assert!(!session.directory.exists());
}

#[test]
fn stop_cleans_up_after_a_server_that_died() {
    let home = Home::new();
    let session = Stubborn::start(&home, &[]);
    assert_eq!(home.json(&["list"])[0]["dead"], false);
    session.kill_server();
    assert!(alive(session.program), "it outlives its terminal");
    assert_eq!(home.json(&["list"])[0]["dead"], true);
    let list = shown(&home.drive(&["list"]));
    assert!(list.contains("DEAD"), "{list}");

    let stopped = home.json(&["stop"]);
    assert_eq!(stopped["ok"], true, "{stopped:#}");
    let notes = notes(std::slice::from_ref(&stopped));
    assert!(notes.contains("had already ended"), "{notes}");
    assert!(notes.contains("outlived its terminal"), "{notes}");
    assert_has_script(&stopped);
    assert!(!alive(session.program), "the program ended");
    assert!(!session.directory.exists());
}

/// The shell ends with its terminal; what it started with `nohup` does not.
#[test]
fn stop_ends_what_a_dead_program_left_after_its_server_died() {
    let home = Home::new();
    let file = home.path().join("worker");
    let program = format!(
        "(trap '' HUP; exec sleep 600) & echo $! > '{}'; echo up; wait",
        file.display()
    );
    let started = home.json(&["start", "--name", "left", "--", "sh", "-c", &program]);
    assert_eq!(started["ok"], true, "{started:#}");
    assert_eq!(home.json(&["wait", "--text", "up"])["ok"], true);
    let directory = home.path().join("drive/left");
    let record = std::fs::read(directory.join("session.json")).expect("the record");
    let record: serde_json::Value = serde_json::from_slice(&record).expect("JSON");
    let leader = record["program"]["pid"].as_i64().expect("the shell's id");
    let leader = libc::pid_t::try_from(leader).expect("a process id");
    let worker = std::fs::read_to_string(&file).expect("the worker's id");
    let worker: libc::pid_t = worker.trim().parse().expect("a process id");
    let server = pid_in(&server_metadata(&directory));
    // SAFETY: the server this test started, which is not collected before it is gone.
    assert_eq!(unsafe { libc::kill(server, libc::SIGKILL) }, 0);
    bmux_test_support::wait::until("the shell to end", || !alive(leader));
    assert!(alive(worker), "the worker outlives them");

    let stopped = home.json(&["stop"]);
    assert_eq!(stopped["ok"], true, "{stopped:#}");
    let notes = notes(std::slice::from_ref(&stopped));
    assert!(notes.contains(&format!("process {worker}")), "{notes}");
    assert!(!alive(worker), "the worker ended");
    assert!(!directory.exists());
}

/// A server that answers is asked to end, though it cannot report on the program.
#[test]
fn stop_asks_a_server_that_does_not_know_the_program() {
    let home = Home::new();
    let session = Stubborn::start(&home, &[]);
    // As an older bmux wrote it, without the server's identity.
    session.change_server(
        |record| {
            record["server"] = serde_json::Value::Null;
            record["execution_token"] = switchy_uuid::Uuid::new_v4().to_string().into();
        },
        u32::try_from(session.server).expect("a process id"),
    );
    let stopped = home.json(&["stop"]);
    assert_eq!(stopped["ok"], true, "{stopped:#}");
    let notes = notes(std::slice::from_ref(&stopped));
    assert!(notes.contains("failed to report"), "{notes}");
    assert!(!notes.contains("with a signal"), "{notes}");
    assert!(!alive(session.server) && !alive(session.program));
    assert!(!session.directory.exists());
}

/// A server that ended as asked left nothing of the program's. What has the number of its
/// session then is another's, also when that one's leader has ended too.
#[test]
fn stop_leaves_a_session_alone_that_got_the_programs_number() {
    use std::os::unix::process::CommandExt as _;
    let home = Home::new();
    let session = Stubborn::start(&home, &[]);
    let file = home.path().join("other");
    let mut leader = Command::new("sh");
    leader.args([
        "-c",
        &format!("sleep 600 >/dev/null 2>&1 & echo $! > '{}'", file.display()),
    ]);
    // SAFETY: setsid is async-signal-safe and takes nothing.
    unsafe {
        leader.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut leader = leader.spawn().expect("a session");
    let number = leader.id();
    assert!(leader.wait().expect("its exit").success());
    let other = std::fs::read_to_string(&file).expect("the member's id");
    let other: libc::pid_t = other.trim().parse().expect("a process id");
    session.change_server(
        |record| {
            record["program"]["pid"] = number.into();
            record["program"]["started"]["at"] = 1.into();
        },
        u32::try_from(session.server).expect("a process id"),
    );
    let stopped = home.json(&["stop"]);
    let still_runs = alive(other);
    // SAFETY: the process this test started.
    unsafe { libc::kill(other, libc::SIGKILL) };
    assert_eq!(stopped["ok"], true, "{stopped:#}");
    assert!(still_runs, "stop ended a process of somebody else");
    assert!(!alive(session.server) && !alive(session.program));
    assert!(!session.directory.exists());
}

#[test]
fn starts_at_the_same_moment_leave_each_other_alone() {
    let home = Home::new();
    let start_two = |options: &[&str]| -> Vec<Output> {
        let barrier = std::sync::Barrier::new(2);
        let start = || {
            let mut start = vec!["start"];
            start.extend(options);
            start.extend(["--", "sleep", "600"]);
            barrier.wait();
            home.drive(&start)
        };
        std::thread::scope(|scope| {
            let other = scope.spawn(start);
            vec![start(), other.join().expect("a start")]
        })
    };
    let names = || -> Vec<String> {
        let sessions = home.json(&["list"]);
        let sessions = sessions.as_array().expect("sessions");
        assert!(sessions.iter().all(|one| one["dead"] == false));
        let name = |one: &serde_json::Value| one["name"].as_str().expect("a name").to_owned();
        sessions.iter().map(name).collect()
    };
    for output in start_two(&[]) {
        assert!(output.status.success(), "{}", shown(&output));
    }
    assert_eq!(names(), ["sleep", "sleep-2"]);
    // Of two that want one name, one gets it.
    let named = start_two(&["--name", "same"]);
    let refused: Vec<_> = named.iter().filter(|one| !one.status.success()).collect();
    assert_eq!(
        refused.len(),
        1,
        "{}",
        named.iter().map(shown).collect::<String>()
    );
    assert!(shown(refused[0]).contains("already exists"));
    assert_eq!(names(), ["same", "sleep", "sleep-2"]);
    for name in names() {
        let stopped = home.json(&["-s", &name, "stop"]);
        assert_eq!(stopped["ok"], true, "{stopped:#}");
    }
}

#[test]
fn stop_leaves_a_process_alone_that_got_the_servers_number() {
    let home = Home::new();
    let session = Stubborn::start(&home, &[]);
    session.kill_server();
    let mut other = Command::new("sleep").arg("600").spawn().expect("a process");
    let pid = other.id();
    session.change_server(|record| record["server"]["pid"] = pid.into(), pid);
    assert_eq!(home.json(&["list"])[0]["dead"], true);
    let stopped = home.json(&["stop"]);
    assert_eq!(stopped["ok"], true, "{stopped:#}");
    let still_runs = other.try_wait().expect("its state").is_none();
    other.kill().expect("end it");
    other.wait().expect("its exit");
    assert!(still_runs, "stop ended a process of somebody else");
    assert!(!session.directory.exists());
}

/// Nothing tells whether the process is the server: it is not signalled, and nothing is lost.
#[test]
fn stop_keeps_the_directory_when_it_cannot_end_the_server() {
    let home = Home::new();
    let session = Stubborn::start(&home, &[]);
    session.kill_server();
    let mut other = Command::new("sleep").arg("600").spawn().expect("a process");
    let pid = other.id();
    session.change_server(|record| record["server"] = serde_json::Value::Null, pid);
    let output = home.drive(&["--json", "stop"]);
    let still_runs = other.try_wait().expect("its state").is_none();
    other.kill().expect("end it");
    other.wait().expect("its exit");
    assert_eq!(output.status.code(), Some(1), "{}", shown(&output));
    let stopped: serde_json::Value = serde_json::from_slice(&output.stdout).expect("a report");
    assert!(
        notes(std::slice::from_ref(&stopped)).contains("directory is kept"),
        "{stopped:#}"
    );
    assert_has_script(&stopped);
    assert!(still_runs && session.directory.join("script.drive").exists());
    // With the process gone, the session can be stopped.
    let again = home.json(&["stop"]);
    assert_eq!(again["ok"], true, "{again:#}");
    assert!(!session.directory.exists());
    assert!(!alive(session.program), "the program ended");
}

/// Runs `work` and keeps the session with this lease in use until it is done, or, with
/// `a_command_takes_over`, until a drive command renews the lease. A busy machine can take longer
/// than the idle limit to start a program.
fn in_use_during<T>(lease: &Path, a_command_takes_over: bool, work: impl FnOnce() -> T + Send) -> T
where
    T: Send,
{
    std::thread::scope(|scope| {
        let work = scope.spawn(work);
        // Times long past, so that one set by a drive command is told from these.
        let mut ours = std::time::SystemTime::UNIX_EPOCH;
        let mut held = false;
        loop {
            let modified = lease.metadata().and_then(|file| file.modified()).ok();
            let renewed = held && modified.is_some_and(|modified| modified != ours);
            if work.is_finished() || (a_command_takes_over && renewed) {
                break;
            }
            if let Ok(file) = std::fs::File::options().write(true).open(lease) {
                ours += Duration::from_secs(1);
                file.set_modified(ours).expect("hold the lease");
                held = true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        work.join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

#[test]
fn a_session_nobody_uses_ends_at_its_idle_limit() {
    let home = Home::new();
    let lease = home.path().join("drive/stubborn/sb/r/lease");
    let session = in_use_during(&lease, false, || {
        Stubborn::start(&home, &["--idle-limit", "4"])
    });
    // One command longer than the limit is use all along.
    let waited = in_use_during(&lease, true, || {
        home.json(&["wait", "--text", "never", "--timeout", "9"])
    });
    assert_eq!(waited["ok"], false, "{waited:#}");
    assert!(alive(session.server), "the session was in use");
    bmux_test_support::wait::until("the server to end", || !alive(session.server));
    assert_eq!(home.json(&["list"])[0]["dead"], true);
    let stopped = home.json(&["stop"]);
    assert_eq!(stopped["ok"], true, "{stopped:#}");
    assert_has_script(&stopped);
    assert!(!alive(session.program), "the program ended");
}
