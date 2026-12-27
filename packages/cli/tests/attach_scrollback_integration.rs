//! Scrollback views of a real attach client: copying many pages from one, and freeing the capture
//! of a frozen one lost to a full resync.
//!
//! The client runs under `bmux drive` (a real terminal); its server is an isolated fixture
//! server, paused for a while so that a request of the client times out: it then asks for
//! everything again.
#![cfg(all(unix, feature = "bundled-plugin-playbook"))]

#[allow(dead_code)]
mod support;

#[path = "support/drive.rs"]
mod drive;

use bmux_test_support::wait::until;
use drive::Drive;

/// A server process stopped until this is dropped.
struct Paused(String);

impl Paused {
    fn new(server: &support::ServerEnv) -> Self {
        let paused = Self(server.server_pid().expect("running server").to_string());
        paused.signal("-STOP");
        paused
    }

    fn signal(&self, signal: &str) {
        let status = std::process::Command::new("kill")
            .args([signal, &self.0])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill {signal} the isolated server");
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        self.signal("-CONT");
    }
}

/// The bytes all frozen captures held when the server last took or freed one.
fn captured_bytes(server: &support::ServerEnv) -> Option<usize> {
    let logs = server.server_output_and_logs();
    let (before, _) = logs.rsplit_once(" bytes held in all")?;
    let (_, bytes) = before.rsplit_once(' ')?;
    Some(bytes.parse().expect("a byte count"))
}

/// How many requests of the client timed out; it asks for everything again after each.
fn timed_out(server: &support::ServerEnv) -> usize {
    let logs = server.server_output_and_logs();
    logs.matches("attach.failure.transient").count()
}

#[test]
fn a_full_resync_frees_the_capture_of_a_frozen_view() {
    let mut server = support::ServerEnv::new("attach-scrollback");
    server.isolate_shell_config();
    server.write_config(
        "[behavior.scrollback]\nmode = 'frozen'\n\
         [keybindings.modes.insert.bindings]\n'ctrl+a [' = 'enter_scroll_mode'\n",
    );
    server.log_level = Some("debug");
    server.start();
    support::assert_success(&server.run(&["session", "new", "frozen"]), "create session");
    support::assert_success(
        &server.run(&["new-tab", "--session", "frozen", "--name", "history"]),
        "create tab",
    );

    let drive = Drive::new();
    // Timeouts are counted by the client's warnings, which `Drive` turns off by default.
    drive.attach(&server, "frozen", &[("BMUX_LOG_LEVEL", "warn")]);
    drive.ok(&["wait", "--text", "history", "--timeout", "60"], "attach");
    drive.ok(
        &[
            "type",
            "seq 300; echo $((6*7))rows",
            "--enter",
            "--no-screen",
        ],
        "fill the history",
    );
    drive.ok(&["wait", "--text", "42rows", "--timeout", "60"], "output");
    assert_eq!(captured_bytes(&server), None, "nothing frozen yet");

    drive.ok(&["press", "--no-screen", "C-a", "["], "enter copy mode");
    until("the capture", || {
        captured_bytes(&server).is_some_and(|bytes| bytes > 0)
    });

    let before = timed_out(&server);
    let paused = Paused::new(&server);
    drive.ok(&["resize", "90x28", "--no-screen"], "resize");
    until("a request to time out", || timed_out(&server) > before);
    drop(paused);

    until("the capture to be freed", || {
        captured_bytes(&server) == Some(0)
    });
    // Freed by asking, not by the client going away: it still takes input, now in live output.
    drive.ok(
        &["type", "echo $((6*7))live", "--enter", "--no-screen"],
        "type",
    );
    drive.ok(&["wait", "--text", "42live", "--timeout", "60"], "output");

    drop(drive);
    server.finish();
}

/// A clipboard of the client's own: what it copies is in a file.
struct Clipboard {
    root: std::path::PathBuf,
    env: Vec<(&'static str, String)>,
}

impl Clipboard {
    fn new(server: &support::ServerEnv) -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let root = server.root().join("clipboard");
        std::fs::create_dir_all(&root).expect("create clipboard directory");
        // The commands bmux runs on Linux and macOS. The text appears whole or not at all.
        let script = "#!/bin/sh\nd=${0%/*}\ncat >\"$d/part\" && mv \"$d/part\" \"$d/text\"\n";
        for name in ["wl-copy", "pbcopy"] {
            let command = root.join(name);
            std::fs::write(&command, script).expect("write clipboard command");
            std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700))
                .expect("make clipboard command executable");
        }
        let path = std::env::var("PATH").unwrap_or_default();
        let env = vec![
            ("PATH", format!("{}:{path}", root.display())),
            ("BMUX_CLIPBOARD_BACKEND", "command".into()),
            ("WAYLAND_DISPLAY", "bmux-test-none".into()),
            ("DISPLAY", String::new()),
        ];
        Self { root, env }
    }

    fn take(&self) -> Option<String> {
        let path = self.root.join("text");
        let text = std::fs::read_to_string(&path).ok()?;
        std::fs::remove_file(path).expect("empty the clipboard");
        Some(text)
    }
}

/// The pane prints a thousand lines and goes on printing. A selection from its screen to 20 pages
/// up is copied whole, whether the view stays (`y`) or is left at once (Enter).
fn copies_twenty_pages(mode: &str) {
    let mut server = support::ServerEnv::new(&format!("copy-{mode}"));
    server.isolate_shell_config();
    server.write_config(&format!(
        "[behavior.scrollback]\nmode = '{mode}'\n\
         [keybindings.modes.insert.bindings]\n'ctrl+a [' = 'enter_scroll_mode'\n",
    ));
    server.start();
    support::assert_success(&server.run(&["session", "new", "copy"]), "create session");
    support::assert_success(
        &server.run(&["new-tab", "--session", "copy", "--name", "history"]),
        "create tab",
    );
    let clipboard = Clipboard::new(&server);
    let env = clipboard
        .env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect::<Vec<_>>();
    let drive = Drive::new();
    drive.attach(&server, "copy", &env);
    drive.ok(&["wait", "--text", "history", "--timeout", "60"], "attach");
    drive.ok(
        &[
            "type",
            "seq -f 'line %04g' 1000; (while sleep 0.1; do echo more; done) &",
            "--enter",
            "--no-screen",
        ],
        "fill the history",
    );
    drive.ok(&["wait", "--text", "more", "--timeout", "60"], "output");

    for copy in ["y", "enter"] {
        let mut keys = vec!["press", "--no-screen", "C-a", "[", "v"];
        keys.extend(["pageup"; 20]);
        keys.push(copy);
        drive.ok(&keys, "select twenty pages and copy them");
        let mut copied = None;
        until("the copied text", || {
            copied = clipboard.take();
            copied.is_some()
        });
        let copied = copied.unwrap();
        let numbers = copied
            .lines()
            .filter_map(|line| line.strip_prefix("line ")?.parse::<usize>().ok())
            .collect::<Vec<_>>();
        // 20 pages of the 30-row terminal. Which line they begin at depends on the output meanwhile.
        let rows = copied.lines().count();
        assert!((440..=600).contains(&rows), "{mode}, {copy}: {rows} rows");
        assert_eq!(
            numbers,
            (numbers[0]..=1000).collect::<Vec<_>>(),
            "{mode}, {copy}"
        );
        // After them only what the shell printed below.
        let rest = copied.lines().skip(numbers.len()).collect::<Vec<_>>();
        assert!(rest.contains(&"more"), "{mode}, {copy}: {rest:?}");
        if copy == "y" {
            // The selection goes first, then the view.
            drive.ok(&["press", "--no-screen", "C-c", "C-c"], "leave copy mode");
        }
    }
    // The view was left with Enter: the pane shows its output again.
    drive.ok(&["wait", "--gone", "line 0"], "live output");

    drop(drive);
    server.finish();
}

#[test]
fn a_selection_of_many_pages_is_copied_from_a_live_view() {
    copies_twenty_pages("live");
}

#[test]
fn a_selection_of_many_pages_is_copied_from_a_frozen_view() {
    copies_twenty_pages("frozen");
}

/// Space can be bound, behind a prefix and with a modifier, and is typed otherwise.
#[test]
fn bindings_for_space_fire_in_an_attached_terminal() {
    let mut server = support::ServerEnv::new("attach-space");
    server.isolate_shell_config();
    server.write_config(
        "[keybindings.modes.insert.bindings]\n\
         'ctrl+a space' = 'plugin:bmux.tabs:new-tab --name afterprefix'\n\
         'ctrl+space' = 'plugin:bmux.tabs:new-tab --name withctrl'\n",
    );
    server.start();
    support::assert_success(&server.run(&["session", "new", "space"]), "create session");
    support::assert_success(
        &server.run(&["new-tab", "--session", "space", "--name", "first"]),
        "create tab",
    );

    let drive = Drive::new();
    drive.attach(&server, "space", &[]);
    drive.ok(&["wait", "--text", "first", "--timeout", "60"], "attach");
    for (keys, tab) in [
        (&["C-a", "Space"][..], "afterprefix"),
        (&["C-Space"], "withctrl"),
    ] {
        drive.ok(&[&["press", "--no-screen"], keys].concat(), "press");
        drive.ok(&["wait", "--text", tab, "--timeout", "60"], tab);
    }
    drive.ok(
        &["type", "echo $((6*7)) typed", "--enter", "--no-screen"],
        "type",
    );
    drive.ok(&["wait", "--text", "42 typed", "--timeout", "60"], "output");

    drop(drive);
    server.finish();
}
