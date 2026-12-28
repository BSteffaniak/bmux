//! A look that is only being tried goes away with its client.
//!
//! With the Appearance panel open and a preview on show, the connection is cut, or the client
//! is killed. What was there before comes back exactly, whether the window follows the look of
//! all windows or has kept one of its own, and no other window changes meanwhile.
//!
//! The clients run under `bmux drive` (real terminals) on one isolated server.
#![cfg(all(unix, feature = "bundled-plugin-playbook"))]

#[allow(dead_code)]
mod support;

#[path = "support/drive.rs"]
mod drive;

use drive::Drive;
use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CONFIG: &str = include_str!("fixtures/playbooks/theme_picker_real_attach.toml");
/// Where its borders' gradient starts.
const AURORA: &str = "#45e0b8";
/// Within the 30 seconds after which the server ends a preview nobody renews, and then some.
const SOON: Duration = Duration::from_secs(90);

/// A socket in front of the server's, whose connections can be cut.
struct Cable {
    folder: PathBuf,
    ends: Arc<Mutex<Vec<UnixStream>>>,
}

impl Cable {
    fn to(server: &support::ServerEnv) -> Self {
        let bmux_ipc::IpcEndpoint::UnixSocket(socket) = server.endpoint() else {
            panic!("not a Unix socket");
        };
        // Short: the path must fit a Unix socket address.
        let id = switchy_uuid::Uuid::new_v4().simple().to_string();
        let folder = bmux_test_tmp::root().join(format!("cable-{}", &id[..8]));
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("make the folder private");
        let listener = UnixListener::bind(folder.join("server.sock")).expect("listen");
        let ends = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&ends);
        std::thread::spawn(move || {
            for near in listener.incoming() {
                let (Ok(near), Ok(far)) = (near, UnixStream::connect(&socket)) else {
                    continue;
                };
                let copy = |end: &UnixStream| end.try_clone().expect("socket");
                kept.lock().expect("ends").extend([copy(&near), copy(&far)]);
                pass_on(copy(&near), copy(&far));
                pass_on(far, near);
            }
        });
        Self { folder, ends }
    }

    fn cut(&self) {
        for end in self.ends.lock().expect("ends").drain(..) {
            let _ = end.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Cable {
    fn drop(&mut self) {
        self.cut();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn pass_on(mut from: UnixStream, mut to: UnixStream) {
    std::thread::spawn(move || {
        let mut bytes = [0; 16 * 1024];
        while let Ok(some @ 1..) = from.read(&mut bytes) {
            if to.write_all(&bytes[..some]).is_err() {
                break;
            }
        }
        let _ = to.shutdown(Shutdown::Both);
        let _ = from.shutdown(Shutdown::Both);
    });
}

/// A terminal with a client in it.
struct Window(Drive);

impl Window {
    fn open(server: &support::ServerEnv, session: &str, through: Option<&Path>) -> Self {
        let drive = Drive::new();
        let folder = through.map(|folder| folder.to_str().expect("utf-8"));
        let extra: Vec<_> = folder
            .map(|to| ("BMUX_RUNTIME_DIR", to))
            .into_iter()
            .collect();
        drive.attach(server, session, &extra);
        drive.ok(&["wait", "--text", "lifeboat", "--timeout", "60"], "attach");
        Self(drive)
    }

    fn press(&self, keys: &[&str]) {
        let mut words = vec!["press"];
        words.extend(keys);
        words.push("--no-screen");
        self.0.ok(&words, "press keys");
    }

    fn wait(&self, text: &str) {
        self.0
            .ok(&["wait", "--text", text, "--timeout", "60"], text);
    }

    /// Choose the theme `name`, described as `about`, without keeping it.
    fn try_look(&self, name: &str, about: &str) {
        self.press(&["M-t"]);
        self.wait("Search themes");
        self.0.ok(&["type", name, "--no-screen"], "search");
        self.wait(about);
    }

    fn keep_look(&self, name: &str, about: &str, window_only: bool) {
        self.try_look(name, about);
        if window_only {
            self.press(&["C-t"]);
        }
        self.press(&["Enter"]);
        self.wait(&format!("theme: {name}"));
        self.0.ok(
            &[
                "wait",
                "--gone",
                &format!("theme: {name}"),
                "--timeout",
                "60",
            ],
            "the report goes",
        );
    }

    /// Every cell with its style, except on the bar, which has messages and times.
    fn look(&self) -> serde_json::Value {
        let report = self.0.run(&["look", "--json"]);
        let report: serde_json::Value =
            serde_json::from_slice(&report.stdout).expect("a report in JSON");
        let screen = &report["screen"];
        let rows = screen["rows"].as_u64().expect("rows");
        let on_bar = |row: u64| row == 1 || row == rows;
        let lines: Vec<_> = (1..)
            .zip(screen["lines"].as_array().expect("lines"))
            .filter(|(row, _)| !on_bar(*row))
            .map(|(_, line)| line)
            .collect();
        let spans: Vec<_> = screen["spans"]
            .as_array()
            .expect("spans")
            .iter()
            .filter(|span| !on_bar(span["row"].as_u64().expect("row")))
            .collect();
        serde_json::json!([screen["base_style"], lines, spans])
    }

    fn contains(&self, color: &str) -> bool {
        let report = self.0.run(&["look", "--json"]);
        String::from_utf8_lossy(&report.stdout).contains(color)
    }

    fn shows(&self, look: &serde_json::Value, what: &str) {
        let start = Instant::now();
        loop {
            let now = self.look();
            if now == *look {
                return;
            }
            assert!(start.elapsed() < SOON, "{what}:\n{now}\ninstead of\n{look}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn kill(&self, session: &str) {
        let args = format!("/bmux attach {session}");
        let list = std::process::Command::new("ps")
            .args(["-axww", "-o", "pid=,args="])
            .output()
            .expect("ps");
        let list = String::from_utf8_lossy(&list.stdout).into_owned();
        let pids: Vec<_> = list
            .lines()
            .filter_map(|line| line.trim().split_once(' '))
            .filter(|(_, line)| line.trim().ends_with(&args))
            .map(|(pid, _)| pid)
            .collect();
        assert_eq!(pids.len(), 1, "clients of {session}");
        let killed = std::process::Command::new("kill")
            .args(["-KILL", pids[0]])
            .status();
        assert!(killed.expect("kill").success());
        self.0.ok(
            &["wait", "--exit", "--timeout", "30", "--no-screen"],
            "its end",
        );
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Lost {
    Connection,
    Client,
}

fn what_was_there_comes_back(lost: Lost, window_only: bool) {
    let mut server = support::ServerEnv::new("look-lost");
    server.isolate_shell_config();
    server.write_config(CONFIG);
    server.start();
    // The windows show different sessions, so that neither follows what the other does.
    let id = switchy_uuid::Uuid::new_v4().simple().to_string();
    let id = &id[..8];
    let sessions = [format!("mine-{id}"), format!("other-{id}")];
    for session in &sessions {
        support::assert_success(&server.run(&["session", "new", session]), "create session");
        support::assert_success(
            &server.run(&["new-tab", "--session", session, "--name", "lifeboat"]),
            "create tab",
        );
    }
    let cable = Cable::to(&server);
    let mine = Window::open(&server, &sessions[0], Some(&cable.folder));
    let other = Window::open(&server, &sessions[1], None);

    let configured = other.look();
    mine.keep_look("moss", "Deep forest", false);
    let start = Instant::now();
    while other.look() == configured {
        assert!(start.elapsed() < SOON, "the other window follows");
    }
    let (for_all, others) = (mine.look(), other.look());
    if window_only {
        mine.keep_look("dune", "Sun-bleached", true);
    }
    let before = mine.look();
    assert_eq!(before == for_all, !window_only);

    mine.try_look("aurora", "Teal to violet");
    mine.press(&["C-p"]);
    let start = Instant::now();
    while !mine.contains(AURORA) {
        assert!(start.elapsed() < SOON, "aurora is on show: {}", mine.look());
    }
    other.shows(&others, "the other window while a look is tried");

    match lost {
        Lost::Connection => {
            cable.cut();
            mine.wait("Connected again");
            // The first clears the search.
            mine.press(&["Esc"]);
            mine.wait("Your configuration|Search themes");
            mine.press(&["Esc"]);
            mine.shows(&before, "the window connected again");
            // What it has is kept, not another preview: it stays without the panel.
            std::thread::sleep(Duration::from_secs(2));
            mine.shows(&before, "the window a while later");
        }
        Lost::Client => {
            mine.kill(&sessions[0]);
            let again = Window::open(&server, &sessions[0], None);
            again.shows(&for_all, "a new window on the same session");
        }
    }
    other.shows(&others, "the other window in the end");

    drop((mine, other));
    server.finish();
}

#[test]
fn a_cut_connection_restores_the_look_of_all_windows() {
    what_was_there_comes_back(Lost::Connection, false);
}

#[test]
fn a_cut_connection_restores_the_look_of_this_window_only() {
    what_was_there_comes_back(Lost::Connection, true);
}

#[test]
fn a_killed_client_leaves_the_look_of_all_windows() {
    what_was_there_comes_back(Lost::Client, false);
}

#[test]
fn a_killed_client_leaves_the_other_windows_when_it_had_its_own() {
    what_was_there_comes_back(Lost::Client, true);
}
