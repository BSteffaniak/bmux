use super::layout::Direction;
use super::*;
use bmux_pane_runtime_plugin_api::pane_runtime_recorded_events_v1::RecordedSplitDirection;

const SESSION: Uuid = Uuid::from_u128(1);
const A: Uuid = Uuid::from_u128(10);
const B: Uuid = Uuid::from_u128(11);
const C: Uuid = Uuid::from_u128(12);

/// A recording, with its events at the times given in milliseconds.
#[derive(Default)]
struct Recording(Vec<RecordingEventEnvelope>);

impl Recording {
    fn event(
        mut self,
        ms: u64,
        pane_id: Option<Uuid>,
        kind: RecordingEventKind,
        payload: RecordingPayload,
    ) -> Self {
        self.0.push(RecordingEventEnvelope {
            seq: self.0.len() as u64 + 1,
            mono_ns: ms * MS,
            wall_epoch_ms: ms,
            session_id: Some(SESSION),
            pane_id,
            client_id: None,
            kind,
            payload,
        });
        self
    }

    fn typed(self, ms: u64, pane: Uuid, data: &str) -> Self {
        let data = data.as_bytes().to_vec();
        self.event(
            ms,
            Some(pane),
            RecordingEventKind::PaneInputRaw,
            RecordingPayload::Bytes { data },
        )
    }

    fn shown(self, ms: u64, pane: Uuid, data: &str) -> Self {
        let data = data.as_bytes().to_vec();
        self.event(
            ms,
            Some(pane),
            RecordingEventKind::PaneOutputRaw,
            RecordingPayload::Bytes { data },
        )
    }

    fn recorded(self, ms: u64, event: &RecordedEvent) -> Self {
        let event = bmux_ipc::Event::PluginBusEvent {
            kind: bmux_pane_runtime_plugin_api::pane_runtime_recorded_events_v1::EVENT_KIND
                .as_str()
                .to_string(),
            payload: serde_json::to_vec(event).unwrap(),
        };
        self.event(
            ms,
            None,
            RecordingEventKind::ServerEvent,
            RecordingPayload::ServerEvent { event },
        )
    }

    fn layout(self, ms: u64, layout: RecordedLayout) -> Self {
        self.recorded(ms, &RecordedEvent::Layout { value: layout })
    }

    fn closed(self, ms: u64) -> Self {
        self.recorded(
            ms,
            &RecordedEvent::SessionClosed {
                session_id: SESSION,
            },
        )
    }

    fn convert(&self) -> Conversion {
        events_to_playbook(&self.0, Vec::new())
    }

    /// The playbook's steps.
    fn steps(&self) -> Vec<String> {
        steps(&self.convert().playbook)
    }
}

fn steps(playbook: &str) -> Vec<String> {
    playbook
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with(['#', '@']))
        .map(str::to_string)
        .collect()
}

fn pane(pane_id: Uuid) -> RecordedNode {
    RecordedNode::Pane { pane_id }
}

fn split(direction: RecordedSplitDirection, ratio_percent: u8) -> RecordedNode {
    RecordedNode::Split {
        direction,
        ratio_percent,
    }
}

fn layout(nodes: Vec<RecordedNode>, focused: Uuid, cols: u16, rows: u16) -> RecordedLayout {
    let panes = nodes
        .iter()
        .filter_map(|node| match node {
            RecordedNode::Pane { pane_id } => Some(RecordedPane {
                pane_id: *pane_id,
                size: RecordedSize { cols, rows },
                exited: false,
            }),
            RecordedNode::Split { .. } => None,
        })
        .collect();
    RecordedLayout {
        session_id: SESSION,
        size: Some(RecordedSize { cols, rows }),
        layout: nodes,
        panes,
        floating_pane_ids: Vec::new(),
        focused_pane_id: focused,
        zoomed_pane_id: None,
    }
}

fn one_pane() -> RecordedLayout {
    layout(vec![pane(A)], A, 80, 24)
}

fn two_panes(focused: Uuid) -> RecordedLayout {
    layout(
        vec![
            split(RecordedSplitDirection::Vertical, 50),
            pane(A),
            pane(B),
        ],
        focused,
        80,
        24,
    )
}

#[test]
fn a_command_is_typed_once_and_its_output_awaited_and_checked() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(50, A, "$ ")
        .typed(500, A, "e")
        .shown(505, A, "e")
        .typed(650, A, "cho hello")
        .shown(655, A, "cho hello")
        .typed(900, A, "\r")
        .shown(905, A, "\r\nhello 42\r\nit's done\r\n$ ")
        .typed(2000, A, "x");
    assert_eq!(
        recording.steps(),
        [
            "new-session",
            "wait-for pattern='\\$$'",
            "send-keys keys='echo hello\\r'",
            "wait-for pattern='it\\x27s done\\n\\$$'",
            "assert-screen contains='$ echo hello'",
            "assert-screen matches='hello \\d+'",
            "send-keys keys='x'",
        ]
    );
    let warnings = recording.convert().warnings;
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn splits_focus_close_and_resize_become_steps_with_the_playbooks_indexes() {
    let mut wide = two_panes(A);
    wide.size = Some(RecordedSize {
        cols: 100,
        rows: 30,
    });
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(50, A, "a$ ")
        .layout(1000, two_panes(B))
        .shown(1050, B, "b$ ")
        .typed(2000, B, "in b")
        .shown(2010, B, "in b")
        .layout(3000, two_panes(A))
        .typed(3001, B, "!")
        .shown(3010, B, "!")
        .layout(4000, wide)
        .layout(5000, layout(vec![pane(B)], B, 100, 30))
        .typed(5001, B, "?");
    assert_eq!(
        recording.steps(),
        [
            "new-session",
            "wait-for pattern='a\\$$'",
            "split-pane direction=vertical",
            "wait-for pattern='b\\$$' pane=2",
            "send-keys keys='in b'",
            "wait-for pattern='b\\$ in b$' pane=2",
            "focus-pane target=1",
            "send-keys keys='!' pane=2",
            "wait-for pattern='b\\$ in b!$' pane=2",
            "resize-viewport cols=100 rows=30",
            "sleep ms=1000",
            "close-pane target=1",
            "send-keys keys='?'",
        ]
    );
}

#[test]
fn a_recording_begun_in_a_split_session_makes_its_panes_first() {
    let nodes = vec![
        split(RecordedSplitDirection::Horizontal, 30),
        pane(A),
        split(RecordedSplitDirection::Vertical, 50),
        pane(B),
        pane(C),
    ];
    let recording = Recording::default()
        .layout(0, layout(nodes, A, 120, 40))
        .typed(1000, A, "ls\r")
        .shown(1010, A, "ls\r\nfile\r\n$ ")
        .shown(1010, B, "out");
    let conversion = recording.convert();
    assert!(conversion.playbook.contains("@viewport cols=120 rows=40\n"));
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
    assert_eq!(
        steps(&conversion.playbook)[..5],
        [
            "new-session",
            "split-pane direction=horizontal ratio=0.30",
            "split-pane direction=vertical",
            "focus-pane target=1",
            "wait-for pattern='\\S' pane=1",
        ]
    );
}

#[test]
fn a_recording_without_layouts_warns_and_uses_one_pane() {
    let recording = Recording::default()
        .shown(0, A, "$ ")
        .typed(500, A, "ls\r")
        .shown(510, A, "ls\r\n")
        .typed(600, B, "secret");
    let conversion = recording.convert();
    assert_eq!(conversion.warnings.len(), 2, "{:?}", conversion.warnings);
    assert!(conversion.warnings[0].contains("record again"));
    assert!(conversion.warnings[1].contains("6 typed bytes are left out"));
    for warning in &conversion.warnings {
        assert!(
            conversion
                .playbook
                .contains(&format!("# warning: {warning}\n"))
        );
    }
    assert!(conversion.playbook.contains("send-keys keys='ls\\r'"));
    assert!(!conversion.playbook.contains("secret"));
}

#[test]
fn a_recording_without_input_warns() {
    let conversion = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        .convert();
    assert_eq!(conversion.warnings.len(), 1);
    assert!(conversion.warnings[0].contains("no typed input"));
}

#[test]
fn an_empty_recording_converts() {
    let conversion = events_to_playbook(&[], Vec::new());
    let steps = steps(&conversion.playbook);
    assert!(steps.is_empty(), "{steps:?}");
}

#[test]
fn it_sleeps_only_where_the_output_did_not_change() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .typed(1000, A, "password\r")
        .typed(1500, A, "next\r")
        .typed(60_000, A, "last\r");
    assert_eq!(
        recording.steps(),
        [
            "new-session",
            "wait-for pattern='\\S'",
            "send-keys keys='password\\r'",
            "sleep ms=500",
            "send-keys keys='next\\r'",
            "sleep ms=2000",
            "send-keys keys='last\\r'",
        ]
    );
}

#[test]
fn slow_output_gets_the_time_it_took() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .typed(1000, A, "make\r")
        .shown(41_000, A, "built\r\n")
        .typed(42_000, A, "x");
    let playbook = recording.convert().playbook;
    assert!(
        playbook.contains("wait-for pattern='built$' timeout=120000"),
        "{playbook}"
    );
    assert!(playbook.contains("\n@timeout 1"), "{playbook}");
}

#[test]
fn output_that_was_still_coming_is_not_taken_for_the_end() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .typed(1000, A, "make\r")
        .shown(1990, A, "compiling")
        .typed(2000, A, "x");
    assert!(
        recording
            .steps()
            .contains(&"wait-for pattern='compiling'".to_string())
    );
}

#[test]
fn a_session_that_ends_as_it_is_told_to_is_not_waited_for() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        .typed(1000, A, "exit\r")
        .shown(1005, A, "exit\r\n")
        .closed(1010);
    assert_eq!(
        recording.steps().last().unwrap(),
        "send-keys keys='exit\\r'"
    );
}

#[test]
fn zoom_and_floating_panes_warn() {
    let mut changed = one_pane();
    changed.zoomed_pane_id = Some(A);
    changed.floating_pane_ids = vec![B];
    let conversion = Recording::default()
        .layout(0, one_pane())
        .typed(10, A, "x")
        .layout(20, changed)
        .convert();
    assert_eq!(conversion.warnings.len(), 2, "{:?}", conversion.warnings);
}

#[test]
fn an_ending_may_begin_with_a_padded_number() {
    // As `wc -c` shows it on macOS.
    let shown = ["       8".to_string(), "$".to_string()];
    let ending = new_ending(&[], &shown, 2).unwrap();
    assert_eq!(ending.regex, "\\d+\\n\\$");
}

#[test]
fn a_pattern_leaves_open_what_differs_from_run_to_run() {
    for (line, regex) in [
        ("pid: 12345", "pid: \\d+"),
        ("user@host:~$", "user@host:~\\$"),
        ("a\\b", "a\\x5cb"),
        (
            "file12 v1.2 x86_64 30ms",
            "file\\d+ v\\d+\\.\\d+ x\\d+_\\d+ \\d+ms",
        ),
        (
            "a Word, NAMES, JavaScript and TypeError",
            "a Word, NAMES, JavaScript and TypeError",
        ),
        (
            "OSError, JSONDecodeError, IOException",
            "OSError, JSONDecodeError, IOException",
        ),
        ("mytmp.kqwertyuio", "mytmp\\.kqwertyuio"),
        ("I am 7", "I am \\d+"),
        // As long as a hash, but still a number to check.
        ("size 12345678", "size \\w+"),
    ] {
        let pattern = line_pattern(line);
        assert_eq!((pattern.regex.as_str(), pattern.variable), (regex, false));
    }
    for (line, regex) in [
        ("/tmp/tmp.aB3xK9pQ2r", "/tmp/tmp\\.\\w+"),
        ("/tmp/tmp.aBcDeFgHiJ", "/tmp/tmp\\.\\w+"),
        ("/tmp/tmp.LQohOBTROY", "/tmp/tmp\\.\\w+"),
        // By chance, these look like a word and a number.
        ("/tmp/tmp.kqwertyuio", "/tmp/tmp\\.\\w+"),
        ("/tmp/tmp.0123456789", "/tmp/tmp\\.\\w+"),
        // As `ls /tmp` shows them.
        ("tmp.kqwertyuio", "tmp\\.\\w+"),
        ("a  tmp.kqwertyuio", "a  tmp\\.\\w+"),
        ("'tmp.kqwertyuio'", "\\x27tmp\\.\\w+\\x27"),
        ("build.LQohOB", "build\\.\\w+"),
        ("[main 1a2b3c4] Fix", "\\[main \\w+\\] Fix"),
        (
            "id 123e4567-e89b-12d3-a456-426614174000.",
            "id [0-9a-fA-F]+(?:-[0-9a-fA-F]+)+\\.",
        ),
        (
            "Sat Dec  6 08:39:01 PM UTC 2026",
            "\\w+ \\w+ +\\d+ \\d+:\\d+:\\d+ [AaPp][Mm] UTC \\d+",
        ),
        ("December 26", "\\w+ +\\d+"),
        ("at 10pm", "at \\d+[AaPp][Mm]"),
    ] {
        let pattern = line_pattern(line);
        assert_eq!((pattern.regex.as_str(), pattern.variable), (regex, true));
    }
}

#[test]
fn the_ending_is_as_long_as_it_takes_to_be_new() {
    let lines = |text: &str| text.lines().map(str::to_string).collect::<Vec<_>>();
    let ending = |before: &str, now: &str, shortest: usize| {
        new_ending(&lines(before), &lines(now), shortest).map(|ending| (ending.count, ending.regex))
    };
    let is = |count: usize, regex: &str| Some((count, regex.to_string()));
    // The same prompt again: the line above it tells the two apart.
    assert_eq!(ending("$", "$ ls\na\n$", 1), is(2, "a\\n\\$"));
    assert_eq!(ending("$ a", "$ a", 1), None);
    // Numbers are not a difference.
    assert_eq!(ending("7 $", "12 $", 1), None);
    assert_eq!(ending("", "$", 2), is(1, "\\$"));
    assert_eq!(ending("$ x", "", 1), None);
}

#[test]
fn an_ending_with_a_random_name_begins_with_the_command() {
    let first = "$\n/tmp/tmp.aB3xK9";
    let lines = |text: &str| text.lines().map(str::to_string).collect::<Vec<_>>();
    let ending = |before: &str, now: &str| {
        new_ending(&lines(before), &lines(now), 1).map(|ending| ending.regex)
    };
    let once = "$ mktemp\n/tmp/tmp.aB3xK9\n$";
    assert_eq!(ending("$", once).unwrap(), "\\$ mktemp\\n.*\\n\\$");
    // The same command again: the first answer is not taken for the second.
    let twice = format!("{once} mktemp\n/tmp/tmp.Zz8yQ1\n$");
    assert_eq!(
        ending(once, &twice).unwrap(),
        "\\$ mktemp\\n.*\\n\\$ mktemp\\n.*\\n\\$"
    );
    // Without such a line nearby, the name's own line has to do.
    assert_eq!(ending("", first).unwrap(), "\\$\\n/tmp/tmp\\.\\w+");
    let many = "a1b2c3d4\nb1b2c3d4\nc1b2c3d4\nd1b2c3d4\ne1b2c3d4\n$";
    assert_eq!(ending("$", many).unwrap(), "\\w+\\n\\$");
}

#[test]
fn lines_with_a_date_are_not_checked() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        .typed(500, A, "date; id\r")
        .shown(505, A, "date; id\r\nSat Dec 26 2026\r\nuid=1(user)\r\n$ ");
    let playbook = recording.convert().playbook;
    assert!(
        !playbook.contains("assert-screen matches='\\w"),
        "{playbook}"
    );
    assert!(playbook.contains("uid=\\d+\\(user\\)"), "{playbook}");
}

/// Each pane's output is an answer to what was typed into that pane.
#[test]
fn a_wait_has_the_time_since_its_own_pane_was_typed_into() {
    let recording = Recording::default()
        .layout(0, two_panes(A))
        .typed(1000, A, "make\r")
        .typed(2000, B, "vi\r")
        .typed(39_000, B, "x")
        .shown(41_000, A, "built\r\n")
        .typed(42_000, A, "y");
    let playbook = recording.convert().playbook;
    assert!(
        playbook.contains("wait-for pattern='built$' pane=1 timeout=120000"),
        "{playbook}"
    );
}

/// What is typed ahead does not make the pane any faster.
#[test]
fn typing_ahead_keeps_the_time_of_what_the_pane_is_busy_with() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        .typed(1000, A, "make\r")
        .shown(1005, A, "make\r\n")
        .typed(39_000, A, "l")
        .shown(39_005, A, "l")
        .typed(39_500, A, "s\r")
        .shown(39_505, A, "s\r\n")
        .shown(41_000, A, "built\r\n$ ls\r\nfile\r\n$ ")
        // Answered, so the next command has a time of its own.
        .typed(90_000, A, "id\r")
        .shown(90_005, A, "id\r\nme\r\n$ ");
    let playbook = recording.convert().playbook;
    let timeouts: Vec<&str> = playbook
        .lines()
        .filter_map(|line| Some(line.split_once(" timeout=")?.1))
        .collect();
    assert_eq!(timeouts.last(), Some(&"120000"), "{playbook}");
    assert!(
        playbook
            .trim_end()
            .lines()
            .any(|line| line.ends_with("me\\n\\$$'") || line.ends_with("me\\n\\$'")),
        "{playbook}"
    );
}

/// Only a command that runs takes time, not one that is being written.
#[test]
fn a_pause_within_a_command_is_not_the_time_it_takes() {
    // Dropping a line gives the pane nothing to do either.
    for (begun, shown) in [("mak", "mak"), ("\x15", "")] {
        let playbook = Recording::default()
            .layout(0, one_pane())
            .shown(10, A, "$ ")
            .typed(1000, A, begun)
            .shown(1005, A, shown)
            .typed(601_000, A, "e\r")
            .shown(601_005, A, "e\r\n")
            .shown(641_000, A, "built\r\n$ ")
            .typed(642_000, A, "x")
            .convert()
            .playbook;
        let timeouts: Vec<&str> = playbook
            .lines()
            .filter_map(|line| Some(line.split_once(" timeout=")?.1))
            .collect();
        assert_eq!(timeouts, ["120000"], "{playbook}");
    }
}

#[test]
fn a_shell_that_starts_slowly_is_waited_for() {
    let recording = Recording::default()
        .layout(1000, one_pane())
        .shown(16_000, A, "$ ")
        .typed(17_000, A, "x");
    let playbook = recording.convert().playbook;
    assert!(
        playbook.contains("wait-for pattern='\\$$' timeout=45000"),
        "{playbook}"
    );
    assert!(playbook.contains("\n@timeout "), "{playbook}");
}

/// The lines of the playbook that a warning names, as they are there.
fn named_lines(conversion: &Conversion) -> Vec<&str> {
    let Some(warning) = conversion
        .warnings
        .iter()
        .find(|warning| warning.starts_with("no pane showed"))
    else {
        return Vec::new();
    };
    let named = warning
        .trim_start_matches("no pane showed what line ")
        .split(" of")
        .next()
        .unwrap();
    let lines: Vec<&str> = conversion.playbook.lines().collect();
    named
        .split(", ")
        .map(|number| lines[number.parse::<usize>().unwrap() - 1])
        .collect()
}

#[test]
fn a_password_gets_a_warning_that_does_not_say_it() {
    let begun = || {
        Recording::default()
            .layout(0, one_pane())
            .shown(10, A, "$ ")
            .typed(1000, A, "sudo ls\r")
            .shown(1005, A, "sudo ls\r\nPassword: ")
    };
    let conversion = begun()
        .typed(3000, A, "hun")
        .typed(3200, A, "ter\x7f")
        .typed(5000, A, "2\r")
        .shown(5005, A, "\r\nhunter2 is a file\r\n$ ")
        .typed(6000, A, "ls\r")
        .shown(6005, A, "ls\r\n$ ")
        .convert();
    assert_eq!(
        named_lines(&conversion),
        ["send-keys keys='hunter\\x7f'", "send-keys keys='2\\r'"]
    );
    assert!(
        conversion
            .warnings
            .iter()
            .all(|warning| !warning.contains("hun"))
    );

    // A long playbook has one more line above its steps.
    let conversion = begun()
        .typed(2000, A, "hunter2\r")
        .shown(60_000, A, "\r\n$ ")
        .typed(61_000, A, "x")
        .convert();
    assert!(conversion.playbook.contains("@timeout"));
    assert_eq!(named_lines(&conversion), ["send-keys keys='hunter2\\r'"]);
    // Stars are not it either, and nor is nothing.
    for shown in ["*******\r\n", ""] {
        let conversion = begun().typed(2000, A, "hunter2\r").shown(2005, A, shown);
        assert_eq!(
            named_lines(&conversion.convert()),
            ["send-keys keys='hunter2\\r'"]
        );
    }
}

/// A shell shows what was typed ahead after its first prompt, which can have several
/// lines, and a terminal can set itself up before. A password typed ahead is still told.
#[test]
fn what_is_typed_before_the_first_prompt_is_looked_for_after_it() {
    for (set_up, shown, named) in [
        ("", "echo hello\r\nhello\r\n", &[][..]),
        ("\x1b[?25l\x1b[2J\x1b[H", "echo hello\r\nhello\r\n", &[]),
        ("", "\r\n", &["send-keys keys='echo hello\\r'"]),
    ] {
        let mut recording = Recording::default().layout(0, one_pane());
        if !set_up.is_empty() {
            recording = recording.shown(10, A, set_up);
        }
        let conversion = recording
            .typed(20, A, "echo hello\r")
            .shown(300, A, "\r\nme@host ~/bmux\r\n$ ")
            .shown(310, A, shown)
            .shown(320, A, "\r\nme@host ~/bmux\r\n$ ")
            .convert();
        assert_eq!(named_lines(&conversion), named, "{}", conversion.playbook);
        assert!(
            conversion
                .playbook
                .contains("\nwait-for pattern='\\S'\nsend-keys"),
            "{}",
            conversion.playbook
        );
    }
}

/// A recording at a prompt for a password.
fn asked_for_a_password() -> Recording {
    Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        .typed(1000, A, "sudo ls\r")
        .shown(1005, A, "sudo ls\r\nPassword: ")
}

#[test]
fn a_password_given_up_is_not_hidden_by_what_follows() {
    for (key, answer) in [
        ("\x03", "^C\r\n$ "),
        ("\x04", "\r\nSorry\r\n$ "),
        ("\x15", ""),
        ("\x1a", "^Z\r\n$ "),
    ] {
        // As keys, and all at once.
        let typed = asked_for_a_password()
            .typed(2000, A, "hunter2")
            .typed(2200, A, key)
            .shown(2205, A, answer)
            .typed(4000, A, "ls\r")
            .shown(4005, A, "ls\r\n$ ");
        let pasted = asked_for_a_password()
            .typed(2000, A, &format!("hunter2{key}ls\r"))
            .shown(2005, A, &format!("{answer}ls\r\n$ "));
        for recording in [typed, pasted] {
            let conversion = recording.convert();
            let named = named_lines(&conversion);
            assert_eq!(named.len(), 1, "{key:?}: {named:?}");
            assert!(named[0].contains("hunter2"), "{key:?}: {named:?}");
        }
    }
}

#[test]
fn a_password_given_up_with_escape_is_not_hidden_by_what_follows() {
    for key in ["\x1b", "\x1b[27u"] {
        let conversion = asked_for_a_password()
            .typed(2000, A, "hunter2")
            .typed(2200, A, key)
            .typed(4000, A, "ls\r")
            .shown(4005, A, "ls\r\n$ ")
            .convert();
        // The key may be a step of its own.
        let named = named_lines(&conversion);
        assert!(named[0].contains("hunter2"), "{key:?}: {named:?}");
        assert!(
            !named.iter().any(|line| line.contains("ls")),
            "{key:?}: {named:?}"
        );
    }
}

/// Only an editor takes the first keys of a text for commands.
#[test]
fn the_end_of_a_password_on_the_screen_does_not_hide_it() {
    let conversion = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "login: peter2\r\nPassword: ")
        .typed(2000, A, "hunter2")
        .typed(2200, A, "\x1b")
        .convert();
    let named = named_lines(&conversion);
    assert!(named[0].contains("hunter2"), "{named:?}");
}

/// Escape ends what vim inserts, and stands before its commands.
#[test]
fn keys_of_an_editor_get_no_warning() {
    let conversion = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        .typed(1000, A, "vim f\r")
        .shown(1005, A, "vim f\r\n\x1b[?1049h\x1b[H")
        .typed(2000, A, "i")
        .shown(2005, A, "\x1b[24;1H-- INSERT --\x1b[1;1H")
        .typed(2100, A, "hello")
        .shown(2105, A, "hello")
        .typed(3000, A, "\x1b")
        .shown(3005, A, "\x1b[24;1H\x1b[K\x1b[1;5H")
        .typed(4000, A, "dd")
        .shown(4005, A, "\x1b[1;1H\x1b[K")
        .typed(5000, A, "\x1b")
        .typed(6000, A, ":wq")
        .shown(6005, A, "\x1b[24;1H:wq")
        .typed(6100, A, "\r")
        .shown(6105, A, "\r\n\x1b[?1049l$ ")
        .convert();
    let named = named_lines(&conversion);
    assert!(named.is_empty(), "{named:?}");
}

#[test]
fn a_password_in_a_form_is_not_hidden_by_the_other_fields() {
    // Tab, Down, and Shift+Tab from the field below.
    for key in ["\t", "\x1b[B", "\x1bOB", "\x1b[Z"] {
        for answer in ["\x1b[4;1HWelcome", "\r\nWelcome\r\n"] {
            let conversion = Recording::default()
                .layout(0, one_pane())
                .shown(10, A, "Name:\r\nPassword:\x1b[1;7H")
                .typed(1000, A, "alice")
                .shown(1005, A, "alice")
                .typed(2000, A, key)
                .shown(2005, A, "\x1b[2;11H")
                .typed(3000, A, "hunter2")
                .shown(3005, A, "*******")
                .typed(3300, A, "\r")
                .shown(3305, A, answer)
                .convert();
            let named = named_lines(&conversion);
            assert!(
                named.iter().any(|line| line.contains("hunter2")),
                "{key:?}: {named:?}"
            );
        }
    }
}

#[test]
fn a_secret_without_enter_gets_a_warning() {
    // The recording stops, or the prompt takes a PIN of its length by itself.
    let stopped = asked_for_a_password().typed(2000, A, "hunter2");
    assert_eq!(
        named_lines(&stopped.convert()),
        ["send-keys keys='hunter2'"]
    );
    let taken = asked_for_a_password()
        .typed(2000, A, "1234")
        .shown(2005, A, "\r\n$ ");
    assert_eq!(named_lines(&taken.convert()), ["send-keys keys='1234'"]);
    let gone_on = asked_for_a_password()
        .typed(2000, A, "1234")
        .shown(2005, A, "\r\n$ ")
        .typed(4000, A, "sl\x7f\x7fls\r")
        .shown(4005, A, "ls\r\n$ ");
    assert_eq!(named_lines(&gone_on.convert()), ["send-keys keys='1234'"]);
}

#[test]
fn keys_and_text_that_go_on_get_no_warning() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        // Completed twice, once with another case.
        .typed(1000, A, "cd doc")
        .shown(1005, A, "cd doc")
        .typed(1100, A, "\tPr\t")
        .shown(1105, A, "\x08\x08\x08Documents/Projects/")
        .typed(1200, A, "\r")
        .shown(1205, A, "\r\n$ ")
        // Moved in, and dropped.
        .typed(2000, A, "echo ac\x1b[Db")
        .shown(2005, A, "echo ac\x08bc\x08")
        .typed(2100, A, "\x15")
        .shown(2105, A, "\r$ \x1b[K")
        // Keys of a program.
        .typed(3000, A, "less f\r")
        .shown(3005, A, "less f\r\n\x1b[?1049h1\r\n2")
        .typed(4000, A, "jj\x04")
        .shown(4005, A, "\r\n3")
        .typed(5000, A, "k\x15")
        .shown(5005, A, "\r\n4")
        .typed(6000, A, "q")
        .shown(6005, A, "\x1b[?1049l$ ")
        // Not entered when the recording stops.
        .typed(7000, A, "echo later")
        .shown(7005, A, "echo later");
    let conversion = recording.convert();
    let named = named_lines(&conversion);
    assert!(named.is_empty(), "{named:?}");
}

#[test]
fn what_was_shown_gets_no_warning() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        // Typed ahead of its echo, and pasted with several lines.
        .typed(100, A, "one\r")
        .typed(101, A, "two\r")
        .shown(110, A, "one\r\n1\r\n$ two\r\n2\r\n$ ")
        .typed(1000, A, "three\rfour\r")
        .shown(1010, A, "three\r\n3\r\n$ four\r\n$ ")
        // Corrected, completed, from the history, and an empty line.
        .typed(2000, A, "sl")
        .shown(2005, A, "sl")
        .typed(2100, A, "\x7f\x7fls Do\t\r")
        .shown(2105, A, "\x08\x08ls Documents\r\n$ ")
        .typed(3000, A, "\x1b[A\r")
        .shown(3005, A, "ls Documents\r\n$ ")
        .typed(4000, A, "\r")
        .shown(4005, A, "\r\n$ ")
        // Drawn again for each key, with a suggestion after it.
        .typed(5000, A, "l")
        .shown(5005, A, "l\x1b[2ms -l\x1b[0m\x1b[4D")
        .typed(5100, A, "a")
        .shown(5105, A, "\x1b[31ma\x1b[0m\x1b[K")
        .typed(5200, A, "\r")
        .shown(5205, A, "\r\n$ ");
    let warnings = recording.convert().warnings;
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn input_left_out_is_told_of_though_the_session_closed() {
    let warnings = Recording::default()
        .layout(0, one_pane())
        .typed(100, B, "ls\r")
        .typed(200, A, "x")
        .closed(1000)
        .convert()
        .warnings;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("3 typed bytes are left out"));
}

#[test]
fn what_programs_say_after_their_session_closed_does_not_count() {
    let conversion = Recording::default()
        .layout(0, one_pane())
        .closed(1000)
        .shown(1010, A, "\r\n[bmux] pane process exited\r\n")
        .convert();
    let steps = steps(&conversion.playbook);
    assert!(steps.is_empty(), "{steps:?}");
}

/// A program's last output comes before the notice of its end, or after it.
#[test]
fn only_the_notice_is_waited_for_when_a_program_ends() {
    let notice = "\r\n[bmux] pane process exited; layout preserved.\r\n";
    let mut ended = two_panes(A);
    ended.panes[1].exited = true;
    for (first, second) in [("exit\r\n", notice), (notice, "exit\r\n")] {
        for layout_first in [false, true] {
            let recording = Recording::default()
                .layout(0, two_panes(B))
                .shown(10, A, "$ ")
                .shown(10, B, "$ ")
                .typed(1000, B, "exit\r");
            let recording = if layout_first {
                recording
                    .layout(1001, ended.clone())
                    .shown(1002, B, first)
                    .typed(1003, A, "a")
                    .shown(1004, B, second)
            } else {
                recording
                    .shown(1001, B, first)
                    .shown(1002, B, second)
                    .layout(1003, ended.clone())
            };
            let playbook = recording.typed(3000, A, "b").convert().playbook;
            let steps = steps(&playbook);
            let after = steps
                .iter()
                .skip_while(|step| !step.contains("exit\\r"))
                .filter(|step| step.contains("pane=2") && !step.contains("send-keys"))
                .collect::<Vec<_>>();
            assert_eq!(
                after,
                ["wait-for pattern='\\[bmux\\] pane process exited' pane=2"],
                "{playbook}"
            );
        }
    }
}

/// `make; exit` ends as late as `make` does.
#[test]
fn the_notice_gets_the_time_it_took() {
    let recording = Recording::default()
        .layout(0, two_panes(A))
        .shown(10, A, "$ ")
        .typed(1000, A, "make; exit\r")
        .shown(
            41_000,
            A,
            "\r\n[bmux] pane process exited; layout preserved.\r\n",
        )
        .typed(42_000, B, "x");
    let playbook = recording.convert().playbook;
    assert!(
        playbook
            .contains("wait-for pattern='\\[bmux\\] pane process exited' pane=1 timeout=120000\n"),
        "{playbook}"
    );
    let whole = playbook
        .lines()
        .find_map(|line| line.strip_prefix("@timeout "))
        .expect("the playbook has more than the default");
    assert!(whole.parse::<u64>().unwrap() > 120_000, "{playbook}");
}

/// The warnings of a pane of `cols` in which `typed` ended the shell, after it
/// showed `last`.
fn warnings_of_an_end(cols: u16, typed: &str, last: &str) -> Vec<String> {
    let mut ended = layout(vec![pane(A)], A, cols, 24);
    let begin = ended.clone();
    ended.panes[0].exited = true;
    Recording::default()
        .layout(0, begin)
        .shown(10, A, "$ ")
        .typed(1000, A, typed)
        .shown(1005, A, last)
        .shown(1006, A, &format!("\r\n{NOTICE}\r\n"))
        .layout(1010, ended)
        .convert()
        .warnings
}

#[test]
fn output_left_unchecked_as_a_program_ends_warns() {
    for cols in [80, 40] {
        let warnings = warnings_of_an_end(
            cols,
            "make test; exit\r",
            "make test; exit\r\n3 tests failed\r\nexit\r\n",
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("the program in the pane ended"),
            "{warnings:?}"
        );
    }
    assert!(warning_of_unchecked(" pane=2").starts_with("the program in pane 2 ended"));
}

/// A warning that nearly always comes is one that nobody reads.
#[test]
fn an_ordinary_end_does_not_warn() {
    // In 40 columns, the notice takes two rows.
    for cols in [80, 40] {
        for (typed, last) in [
            ("\x04", ""),
            ("\x04", "logout\r\n"),
            ("exit\r", "exit\r\n"),
            // Bash says it once more.
            ("exit\r", "exit\r\nexit\r\n"),
        ] {
            let warnings = warnings_of_an_end(cols, typed, last);
            assert!(warnings.is_empty(), "{cols} {last:?}: {warnings:?}");
        }
    }
}

#[test]
fn a_restarted_pane_warns() {
    let mut ended = one_pane();
    ended.panes[0].exited = true;
    let warnings = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "$ ")
        .typed(1000, A, "exit\r")
        .shown(1005, A, "exit\r\n")
        .layout(1010, ended)
        .layout(3000, one_pane())
        .convert()
        .warnings;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("restarted"));
}

#[test]
fn text_typed_for_another_prompt_is_a_step_of_its_own() {
    let recording = Recording::default()
        .layout(0, one_pane())
        .shown(10, A, "Go on? ")
        .typed(1000, A, "y")
        .shown(1005, A, "y\r\nPassword: ")
        .typed(1300, A, "hunter2")
        .typed(1400, A, "\r");
    let steps = recording.steps();
    assert_eq!(
        steps[2..],
        [
            "send-keys keys='y'",
            "wait-for pattern='Go on\\? y\\nPassword:$'",
            "send-keys keys='hunter2\\r'",
        ]
    );
}

#[test]
fn what_could_not_be_read_is_told_of() {
    let conversion = events_to_playbook(&[], vec!["a part is missing".to_string()]);
    assert!(
        conversion
            .playbook
            .contains("# warning: a part is missing\n")
    );
}

#[test]
fn every_layout_is_made_from_its_first_pane() {
    /// All trees of `count` panes, from `first` on.
    fn trees(first: u128, count: u128) -> Vec<LayoutTree> {
        if count == 1 {
            return vec![LayoutTree::Pane(Uuid::from_u128(first))];
        }
        let mut all = Vec::new();
        for left in 1..count {
            for a in trees(first, left) {
                for b in trees(first + left, count - left) {
                    all.push(LayoutTree::Split {
                        direction: if left % 2 == 0 {
                            Direction::Vertical
                        } else {
                            Direction::Horizontal
                        },
                        ratio_percent: 40,
                        first: Box::new(a.clone()),
                        second: Box::new(b),
                    });
                }
            }
        }
        all
    }
    for count in 1..=5 {
        for wanted in trees(1, count) {
            let mut tree = wanted.first_pane_alone();
            let steps = tree.steps_to(&wanted);
            assert_eq!(tree, wanted);
            assert_eq!(steps.len(), wanted.len() - 1);
        }
    }
}

#[test]
fn a_layout_with_other_panes_never_loses_the_last() {
    let mut tree = LayoutTree::Pane(A);
    let steps = tree.steps_to(&LayoutTree::Pane(B));
    assert_eq!(tree, LayoutTree::Pane(B));
    assert!(matches!(steps[0], LayoutStep::Split { .. }));
    assert_eq!(
        steps[1],
        LayoutStep::Close {
            pane_id: A,
            index: 1
        }
    );
}
