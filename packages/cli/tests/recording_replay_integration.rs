//! `bmux recording replay` in a pseudo terminal, and the asciicast export.
#![cfg(all(unix, feature = "bundled-plugin-recording"))]

use bmux_pty::{PtyCommand, PtyEvent, PtyProcess, PtySize};
use bmux_recording_protocol::{
    DisplayTrackEnvelope, DisplayTrackEvent, RECORDING_FORMAT_VERSION, RecordingEventEnvelope,
    RecordingEventKind, RecordingPayload, write_frame,
};
use bmux_terminal_grid::{GridLimits, GridMode, ProtocolState, TerminalGridStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};
use switchy_uuid::Uuid;

type Envelope = RecordingEventEnvelope<bmux_ipc::Event, bmux_ipc::ErrorCode>;

/// A hang guard only.
const DEADLINE: Duration = Duration::from_secs(60);
const SIZE: (u16, u16) = (60, 10);
/// Modes a program leaves behind, and queries every terminal answers.
const HOSTILE: &[u8] = b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?25l\x1b[>1u\
    \x1b[c\x1b[>c\x1b[6n\x1b[5n\x1b[?2026$p\x1b[>q\x1b]10;?\x07\x1b]11;?\x1b\\\x1bP+q544e\x1b\\";

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = bmux_test_tmp::root().join(format!("bmux-replay-{}", Uuid::new_v4().simple()));
        bmux_test_tmp::create_private_dir(&root).unwrap();
        for directory in DIRECTORIES {
            std::fs::create_dir_all(root.join(directory.1)).unwrap();
        }
        std::fs::write(root.join("config/bmux.toml"), b"").unwrap();
        Self { root }
    }

    fn environment(&self) -> Vec<(String, Option<PathBuf>)> {
        let mut environment: Vec<_> = std::env::vars()
            .filter(|(key, _)| key.starts_with("BMUX_") && key != "BMUX_EXECUTABLE_DIGEST_CACHE")
            .map(|(key, _)| (key, None))
            .collect();
        for (key, directory) in DIRECTORIES {
            environment.push(((*key).to_string(), Some(self.root.join(directory))));
        }
        environment.push(("BMUX_NO_BASE_CONFIG".into(), Some("1".into())));
        environment
    }

    /// A recording of panes that wrote `panes`, and of a display if there is one.
    fn record(&self, name: &str, panes: &[&[(u64, &[u8])]], display: &[(u64, &[u8])]) -> Uuid {
        let id = Uuid::new_v4();
        let directory = self.root.join("recordings").join(id.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        // Older ones are pruned when the plugin starts.
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let started = u64::try_from(started.as_millis()).unwrap();
        let mut events = Vec::new();
        let mut count = 0;
        for pane in panes {
            let pane_id = Uuid::new_v4();
            for (ms, data) in *pane {
                count += 1;
                let event = Envelope {
                    seq: count,
                    mono_ns: ms * 1_000_000,
                    wall_epoch_ms: started + ms,
                    session_id: None,
                    pane_id: Some(pane_id),
                    client_id: None,
                    kind: RecordingEventKind::PaneOutputRaw,
                    payload: RecordingPayload::Bytes {
                        data: data.to_vec(),
                    },
                };
                write_frame(&mut events, &event).unwrap();
            }
        }
        std::fs::write(directory.join("events_0.bin"), &events).unwrap();
        if !display.is_empty() {
            let mut track = Vec::new();
            let mut write = |ms: u64, event| {
                let mono_ns = ms * 1_000_000;
                write_frame(&mut track, &DisplayTrackEnvelope { mono_ns, event }).unwrap();
            };
            let (cols, rows) = SIZE;
            write(0, DisplayTrackEvent::Resize { cols, rows });
            for (ms, data) in display {
                write(
                    *ms,
                    DisplayTrackEvent::FrameBytes {
                        data: data.to_vec(),
                    },
                );
            }
            std::fs::write(
                directory.join(format!("display-{}.bin", Uuid::new_v4())),
                track,
            )
            .unwrap();
        }
        let manifest = serde_json::json!({ "summary": {
            "id": id, "name": name, "format_version": RECORDING_FORMAT_VERSION,
            "capture_input": false, "started_epoch_ms": started,
            "ended_epoch_ms": started + 60_000, "event_count": count,
            "payload_bytes": events.len(), "path": directory, "segments": ["events_0.bin"],
            "total_segment_bytes": events.len(),
        }});
        std::fs::write(directory.join("manifest.json"), manifest.to_string()).unwrap();
        id
    }

    /// Make a recording one whose writer was gone before it was finished.
    fn interrupt(&self, id: Uuid) {
        let manifest = self.root.join(format!("recordings/{id}/manifest.json"));
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        value["outcome"] = serde_json::json!({ "state": "interrupted", "reason": "a power cut" });
        std::fs::write(manifest, value.to_string()).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bmux"));
        command.arg("recording").args(args).current_dir(&self.root);
        for (key, value) in self.environment() {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        command.output().unwrap()
    }

    /// Run a replay as a shell does: the line it prints afterwards tells what
    /// the replay left of the terminal's own settings.
    fn replay(&self, args: &[&str]) -> Replay {
        let script = "before=$(stty -g); \"$@\"; code=$?; \
            [ \"$before\" = \"$(stty -g)\" ] && echo \"SHELL AGAIN $code\" || echo \"TTY CHANGED\"";
        let mut command = PtyCommand::new("/bin/sh")
            .args(["-c", script, "sh", env!("CARGO_BIN_EXE_bmux")])
            .args(["recording", "replay"])
            .args(args)
            .current_dir(&self.root);
        for (key, value) in self.environment() {
            command = match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let process = command.spawn(PtySize::new(SIZE.0, SIZE.1)).unwrap();
        Replay {
            process,
            screen: TerminalGridStream::new(SIZE.0, SIZE.1, GridLimits::default()).unwrap(),
            bytes: Vec::new(),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const DIRECTORIES: &[(&str, &str)] = &[
    ("HOME", "home"),
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_DATA_HOME", "data"),
    ("XDG_STATE_HOME", "state"),
    ("XDG_CACHE_HOME", "tmp"),
    ("XDG_RUNTIME_DIR", "runtime"),
    ("BMUX_CONFIG_DIR", "config"),
    ("BMUX_DATA_DIR", "data"),
    ("BMUX_STATE_DIR", "state"),
    ("BMUX_RUNTIME_DIR", "runtime"),
    ("BMUX_LOG_DIR", "logs"),
    ("BMUX_RECORDINGS_DIR", "recordings"),
    ("TMPDIR", "tmp"),
];

/// A replay and the terminal it runs on.
struct Replay {
    process: PtyProcess,
    screen: TerminalGridStream,
    bytes: Vec<u8>,
}

impl Replay {
    fn text(&self) -> String {
        bmux_terminal_grid::visible_text_lines(self.screen.grid(), 0, usize::from(SIZE.1))
            .iter()
            .map(|line| line.trim_end())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn wait_for(&mut self, what: &str) {
        let deadline = Instant::now() + DEADLINE;
        while !self.text().contains(what) {
            match self
                .process
                .next_event_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Some(PtyEvent::Output(bytes)) => {
                    self.screen.process(&bytes);
                    self.bytes.extend(bytes);
                }
                _ => panic!("no '{what}' on screen:\n{}", self.text()),
            }
        }
    }

    fn press(&self, keys: &str) {
        self.process.writer().unwrap().write(keys).unwrap();
    }

    /// The replay ended with `code`: the terminal is as it was before, and
    /// never got a query.
    fn assert_restored(mut self, code: i32) {
        self.wait_for(&format!("SHELL AGAIN {code}"));
        let grid = self.screen.grid();
        assert_eq!(grid.mode(), GridMode::Main);
        assert_eq!(grid.protocol_state(), ProtocolState::default());
        assert!(grid.cursor().visible);
        assert_eq!(grid.cursor_appearance().shape, 0);
        let sent = String::from_utf8_lossy(&self.bytes);
        assert!(sent.contains("\x1b[?1049h"), "the alternate screen is used");
        for query in [
            "\x1b[c", "\x1b[0c", "\x1b[>c", "\x1b[>0c", "\x1b[6n", "\x1b[5n", "$p", "\x1b[>q",
            "\x1b[>0q", "\x1b[?u", ";?\x07", ";?\x1b", "\x1bP",
        ] {
            assert!(!sent.contains(query), "{query:?} reached the terminal");
        }
        for mode in ["?1000h", "?1006h", "\x1b[>1u"] {
            assert!(!sent.contains(mode), "{mode:?} reached the terminal");
        }
    }
}

fn hostile(text: &str) -> Vec<u8> {
    [HOSTILE, format!("\x1b[2J\x1b[H{text}").as_bytes()].concat()
}

fn hostile_display() -> [(u64, Vec<u8>); 3] {
    [
        (0, hostile("first screen")),
        (20_000, hostile("second screen")),
        (40_000, hostile("third screen")),
    ]
}

fn borrowed(display: &[(u64, Vec<u8>)]) -> Vec<(u64, &[u8])> {
    display
        .iter()
        .map(|(ms, data)| (*ms, data.as_slice()))
        .collect()
}

#[test]
fn seeking_back_shows_the_earlier_screen_and_quitting_restores_the_terminal() {
    let fixture = Fixture::new();
    let display = hostile_display();
    let id = fixture.record("demo", &[], &borrowed(&display)).to_string();
    let mut replay = fixture.replay(&[&id, "--mode", "interactive", "--idle-limit", "none"]);
    replay.wait_for("first screen");
    replay.wait_for("playing");
    replay.press(" ");
    replay.wait_for("paused");
    replay.press("\x1b[F");
    replay.wait_for("third screen");
    replay.wait_for("end  0:40.000 / 0:40.000  step 3/3");
    replay.press("\x1b[D");
    replay.wait_for("second screen");
    replay.wait_for("0:35.000 / 0:40.000  step 2/3");
    assert!(!replay.text().contains("third"), "{}", replay.text());
    replay.press("p");
    replay.wait_for("first screen");
    replay.press("n");
    replay.wait_for("second screen");
    replay.wait_for("0:20.000 / 0:40.000  step 2/3");
    replay.press("h");
    replay.press("q");
    replay.assert_restored(0);
}

#[test]
fn control_c_a_signal_and_the_end_restore_the_terminal() {
    let fixture = Fixture::new();
    let display = hostile_display();
    let id = fixture.record("demo", &[], &borrowed(&display)).to_string();

    let mut replay = fixture.replay(&["demo"]);
    replay.wait_for("first screen");
    replay.press("\x03");
    replay.assert_restored(0);

    let mut replay = fixture.replay(&[&id]);
    replay.wait_for("first screen");
    let killed = Command::new("pkill")
        .args([
            "-TERM",
            "-f",
            &format!("^{} recording replay {id}", env!("CARGO_BIN_EXE_bmux")),
        ])
        .status()
        .unwrap();
    assert!(killed.success());
    replay.wait_for("stopped by a signal");
    replay.assert_restored(1);

    let mut replay = fixture.replay(&[&id, "--speed", "32", "--idle-limit", "1"]);
    replay.wait_for("SHELL AGAIN 0");
    replay.assert_restored(0);
}

#[test]
fn without_a_display_one_pane_is_shown() {
    let fixture = Fixture::new();
    let id = fixture
        .record(
            "panes",
            &[
                &[(0, b"left pane")],
                &[(5, b"right pane, "), (9, b"which wrote more")],
            ],
            &[],
        )
        .to_string();
    let mut replay = fixture.replay(&[&id, "--mode", "interactive"]);
    replay.wait_for("right pane, which wrote more");
    replay.wait_for("pane 2 of 2");
    assert!(!replay.text().contains("left"), "{}", replay.text());
    replay.press("q");
    replay.assert_restored(0);

    let mut replay =
        fixture.replay(&[&id, "--mode", "interactive", "--pane", "1", "--size", "4x5"]);
    replay.wait_for("left\n pan\ne");
    replay.press("q");
    replay.assert_restored(0);

    let missing = fixture.run(&["export", &id, "--output", "x.cast", "--pane", "3"]);
    assert!(!missing.status.success());
    let error = String::from_utf8(missing.stderr).unwrap();
    assert!(error.contains("no single pane matches '3'"), "{error}");
}

#[test]
fn verify_matches_separate_recordings_and_names_the_first_difference() {
    let fixture = Fixture::new();
    let one = fixture.record("one", &[&[(0, b"$ make\r\n"), (900, b"ok\r\n")]], &[]);
    let same = fixture.record("same", &[&[(3, b"$ ma"), (70, b"ke\r\nok\r\n")]], &[]);
    let other = fixture.record("other", &[&[(0, b"$ make\r\n"), (1200, b"no\r\n")]], &[]);
    let verify = |right: Uuid| {
        let output = fixture.run(&[
            "replay",
            &one.to_string(),
            "--mode",
            "verify",
            "--compare-recording",
            &right.to_string(),
        ]);
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    assert_eq!(
        verify(same),
        (
            Some(0),
            "verify PASS: the panes wrote the same output\n".into()
        )
    );
    let (code, text) = verify(other);
    assert_eq!(code, Some(1));
    assert!(
        text.contains("at 0:00.900") && text.contains("at 0:01.200"),
        "{text}"
    );
    let (code, _) = verify(Uuid::new_v4());
    assert_eq!(code, Some(2), "an error is no difference");

    fixture.interrupt(same);
    let (code, text) = verify(same);
    assert_eq!(code, Some(2));
    assert!(!text.contains("PASS"), "{text}");
}

#[test]
fn an_asciicast_holds_the_display() {
    let fixture = Fixture::new();
    let display = hostile_display();
    fixture.record("demo", &[], &borrowed(&display));
    let output = fixture.run(&["export", "demo", "--output", "demo.cast"]);
    assert!(output.status.success(), "{output:?}");
    let cast = fixture.root.join("demo.cast");
    let mode = std::fs::metadata(&cast).unwrap().permissions().mode();
    assert_eq!(
        mode & 0o777,
        0o600,
        "only the user reads the screen's contents"
    );
    let cast = std::fs::read_to_string(cast).unwrap();
    let mut lines = cast
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap());
    let header = lines.next().unwrap();
    assert_eq!(header["version"], 3);
    assert_eq!(
        header["term"],
        serde_json::json!({ "cols": SIZE.0, "rows": SIZE.1 })
    );
    let events: Vec<_> = lines.collect();
    let intervals: f64 = events.iter().map(|event| event[0].as_f64().unwrap()).sum();
    assert!((intervals - 40.0).abs() < 1e-6);
    assert!(events[0][2].as_str().unwrap().contains("first screen"));
}
